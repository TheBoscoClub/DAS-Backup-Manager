mod setup;

use buttered_dasd::backup::{self, BackupLockAttempt, BackupMode, BackupOptions};
use buttered_dasd::config::Config;
use buttered_dasd::db::Database;
use buttered_dasd::forget;
use buttered_dasd::health::{self, HealthStatus};
use buttered_dasd::indexer;
use buttered_dasd::maintenance::HoldsMaintenance;
use buttered_dasd::mount;
use buttered_dasd::progress::{LogLevel, ProgressCallback};
use buttered_dasd::reconcile;
use buttered_dasd::report;
use buttered_dasd::{doctor, maintenance, restore, schedule, scrub, subvol};
use clap::{CommandFactory, Parser, Subcommand};
use clap_complete::{Shell, generate};
use std::path::{Path, PathBuf};

const DEFAULT_DB: &str = buttered_dasd::db::DEFAULT_DB_PATH;
const DEFAULT_CONFIG: &str = "/etc/das-backup/config.toml";

// ---------------------------------------------------------------------------
// CLI progress callback — prints to stderr so stdout stays machine-parseable
// ---------------------------------------------------------------------------

struct CliProgress;

impl ProgressCallback for CliProgress {
    fn on_stage(&self, stage: &str, total_steps: u64) {
        eprintln!("=== {stage} ({total_steps} steps) ===");
    }

    fn on_progress(&self, current: u64, total: u64, message: &str) {
        eprintln!("  [{current}/{total}] {message}");
    }

    fn on_throughput(&self, bytes_per_sec: u64) {
        eprintln!("  throughput: {}/s", report::format_bytes(bytes_per_sec));
    }

    fn on_log(&self, level: LogLevel, message: &str) {
        match level {
            LogLevel::Debug => eprintln!("  [DEBUG] {message}"),
            LogLevel::Info => eprintln!("  [INFO]  {message}"),
            LogLevel::Warning => eprintln!("  [WARN]  {message}"),
            LogLevel::Error => eprintln!("  [ERROR] {message}"),
        }
    }

    fn on_complete(&self, success: bool, summary: &str) {
        if success {
            eprintln!("OK: {summary}");
        } else {
            eprintln!("FAILED: {summary}");
        }
    }
}

// ---------------------------------------------------------------------------
// CLI definition
// ---------------------------------------------------------------------------

#[derive(Parser)]
#[command(
    name = "btrdasd",
    version = buttered_dasd::VERSION,
    about = "ButteredDASD — DAS backup manager with btrbk integration",
    long_about = "ButteredDASD manages BTRFS backups to Direct-Attached Storage (DAS).\n\n\
        Features: btrbk orchestration, content indexing with FTS5 search,\n\
        health monitoring, schedule management, and backup history tracking.",
    after_help = "Examples:\n  \
        btrdasd backup run              Run a full backup pipeline\n  \
        btrdasd backup run --dry-run    Preview without making changes\n  \
        btrdasd restore browse /mnt/backup/root.20260228T030000\n  \
        btrdasd health                  Show drive health and backup status\n  \
        btrdasd scrub status            Show last scrub result per DAS filesystem\n  \
        btrdasd doctor --check-drift    Find unbacked-up subvolumes (source vs config drift)\n  \
        btrdasd schedule show           Show backup schedule and next run times\n  \
        btrdasd search 'report*'        FTS5 search across all indexed files\n  \
        btrdasd subvol list             List all configured subvolumes"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,

    /// Machine-readable JSON output on all read commands
    #[arg(long, global = true)]
    json: bool,
}

/// The mount `forget`/`purge` take their targets through: a `--dry-run`
/// only says whom it would stop and what it would unmount, as the backup
/// job's dry run does (bd su1b.31, su1b.12); never another program's
/// processes signalled nor its mount taken down for a run that deletes
/// nothing.
type DeletionMounter = fn(
    &Config,
    buttered_dasd::raid_guard::Job,
    &dyn buttered_dasd::progress::ProgressCallback,
    &buttered_dasd::maintenance::MaintenanceHeld,
) -> Result<mount::MountGuard, mount::MountError>;

fn deletion_mounter(dry_run: bool) -> DeletionMounter {
    if dry_run {
        mount::ensure_targets_mounted_dry_run
    } else {
        mount::ensure_targets_mounted
    }
}

/// Which command [`run_deletion`] runs for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Deletion {
    Forget,
    Purge,
}

impl Deletion {
    /// Only `purge` deletes the source copy; `forget` leaves it and says so.
    fn deletes_on_source(self) -> bool {
        self == Self::Purge
    }
}

/// Shared driver for `forget` and `purge`: lock, mount, select, delete, report.
///
/// Both commands differ in how they select snapshots, so selection is the
/// closure, and in whether the source copy goes too; everything dangerous is
/// [`forget::delete_copies`], written once.
fn run_deletion<F>(
    db: &str,
    config: &Path,
    json: bool,
    dry_run: bool,
    kind: Deletion,
    select: F,
) -> Result<Ran, Box<dyn std::error::Error>>
where
    F: FnOnce(
        &Database,
        &[buttered_dasd::db::Snapshot],
    ) -> rusqlite::Result<Result<forget::ForgetPlan, forget::ForgetRefusal>>,
{
    let cfg = Config::load(config)?;
    let verb = match kind {
        Deletion::Forget => "forget",
        Deletion::Purge => "purge",
    };

    // Deleting subvolumes on the targets is maintenance: same interlock.
    let locks = match reconcile::try_acquire_locks(&format!("btrdasd {verb}"))? {
        reconcile::LockAttempt::Acquired(locks) => locks,
        reconcile::LockAttempt::Deferred(why) => {
            println!("{}", forget::format_deferred(&why, json));
            return Ok(Ran::Deferred);
        }
    };

    let progress = CliProgress;
    let mut sources = mount::ensure_sources_mounted(&cfg, &progress);
    let mut guard = deletion_mounter(dry_run)(
        &cfg,
        buttered_dasd::raid_guard::Job::Forget,
        &progress,
        locks.maintenance(),
    )?;

    let outcome = (|| -> Result<
        (forget::ForgetPlan, forget::DeletionOutcome),
        Box<dyn std::error::Error>,
    > {
        let database = Database::open(db)?;
        let snapshots = database.list_snapshots()?;
        let plan = match select(&database, &snapshots)? {
            Ok(p) => p,
            Err(forget::ForgetRefusal::LiveSeries(name)) => {
                return Err(format!(
                    "refusing: the pattern also matches '{name}', a series btrbk is \
                     still backing up, or a retired or top-level one whose backups are kept \
                     until `btrdasd subvol expire` removes them — narrow the pattern"
                )
                .into());
            }
            Err(forget::ForgetRefusal::NoMatch) => return Err("nothing matched".into()),
        };
        let done = forget::delete_copies(
            &forget::DeletionJob {
                config: &cfg,
                database: &database,
                verified: &checked_roots(&cfg),
                is_mountpoint: &buttered_dasd::health::is_mountpoint,
                runner: &buttered_dasd::fsutil::SystemRunner,
                delete_on_source: kind.deletes_on_source(),
                dry_run,
            },
            &plan,
        )?;
        Ok((plan, done))
    })();

    let mut still_mounted = guard.unmount(&progress);
    still_mounted.extend(sources.unmount(&progress));
    let (plan, done) = outcome?;

    if json {
        println!(
            "{}",
            serde_json::json!({
                "verb": verb,
                "dry_run": dry_run,
                "matched": plan.candidates.len(),
                "series": plan.series.len(),
                "deleted": done.count(|r| *r == forget::CopyResult::Deleted),
                "failed": done.left_behind(),
                "complete": done.complete(),
                "copies": done.copies,
                "next_backup": done.resend,
                "index_errors": done.index_errors,
                "not_looked_at": done.not_looked_at,
            })
        );
    } else {
        print!("\n{}", forget::format_deletion(&plan, &done, dry_run));
    }
    mount::require_released(&still_mounted)?;
    Ok(if done.complete() {
        Ran::Done
    } else {
        Ran::Failed
    })
}

/// Per-target reindex outcome: label, snapshots indexed, snapshots on disk.
type ReindexOutcome = Vec<(String, usize, usize, usize)>;

/// The configured target roots that are mounted AND are their filesystem's top
/// level (`findmnt`), with every refusal and every unchecked target (no
/// `mount_uuid`) said on stderr. A refused root is never walked or reconciled.
fn checked_roots(cfg: &Config) -> reconcile::VerifiedRoots {
    let verified = reconcile::verify_target_roots(
        &cfg.targets,
        &buttered_dasd::health::is_mountpoint,
        &buttered_dasd::health::mount_uuid_fsroot,
    );
    for (_, why) in &verified.refused {
        eprintln!("{why}");
    }
    for label in &verified.unchecked {
        eprintln!("{label}: no mount_uuid configured — mount identity not verified");
    }
    verified
}

/// Prune index rows for snapshots that have disappeared from mounted targets.
///
/// Callers MUST invoke this while the targets are mounted — `plan_reconcile`
/// refuses to prune anything under a root that is not a verified mountpoint, so
/// calling it with everything unmounted is safe but useless (bd DAS-Backup-Manager-cu8).
fn run_reconcile(
    database: &Database,
    cfg: &Config,
    verified: &reconcile::VerifiedRoots,
    dry_run: bool,
) -> rusqlite::Result<reconcile::PruneStats> {
    let (plan, stats) = reconcile_index(database, cfg, verified, dry_run)?;
    for kept in &plan.kept {
        eprintln!("Reconcile kept {kept}");
    }
    Ok(stats)
}

/// Plan one reconcile pass and, unless `dry_run`, carry it out. No source is
/// mounted for it: a row that needs one not mounted now is kept, and said.
fn reconcile_index(
    database: &Database,
    cfg: &Config,
    verified: &reconcile::VerifiedRoots,
    dry_run: bool,
) -> rusqlite::Result<(reconcile::ReconcilePlan, reconcile::PruneStats)> {
    let plan = reconcile::plan(database, cfg, verified, &|volume, device| {
        buttered_dasd::adopt::verify_volume(
            &buttered_dasd::fsutil::SystemRunner,
            &buttered_dasd::health::is_mountpoint,
            volume,
            device,
        )
        .map(drop)
    })?;
    let stats = if dry_run {
        reconcile::PruneStats::default()
    } else {
        reconcile::apply(database, &plan)?
    };
    Ok((plan, stats))
}

#[derive(Subcommand)]
enum Commands {
    /// Index all new snapshots on a backup target
    ///
    /// Waits for the DAS maintenance lock before mounting the targets
    /// (EXIT CODE 75 with --no-wait while it is held).
    Walk {
        /// Path to backup target mount point
        target: PathBuf,
        /// Path to SQLite database
        #[arg(long, default_value = DEFAULT_DB)]
        db: String,
        /// Path to config.toml (for auto-mounting targets)
        #[arg(long, default_value = DEFAULT_CONFIG)]
        config: PathBuf,
        /// Do not wait for the DAS maintenance lock: while a backup, scrub or
        /// other job holds it, exit 75 at once without mounting anything
        #[arg(long)]
        no_wait: bool,
    },
    /// Full-text search across indexed files
    Search {
        /// FTS5 search query (supports prefix: "report*")
        query: String,
        /// Path to SQLite database
        #[arg(long, default_value = DEFAULT_DB)]
        db: String,
        /// Maximum results to return
        #[arg(long, default_value = "50")]
        limit: i64,
    },
    /// List files in a specific snapshot
    List {
        /// Snapshot path or name.timestamp pattern
        snapshot: String,
        /// Path to SQLite database
        #[arg(long, default_value = DEFAULT_DB)]
        db: String,
    },
    /// Show database statistics
    Info {
        /// Path to SQLite database
        #[arg(long, default_value = DEFAULT_DB)]
        db: String,
    },
    /// Delete obsolete snapshots whose series name matches a pattern
    Forget {
        /// Glob over the snapshot SERIES name, e.g. 'Projects-old-name'
        pattern: String,
        #[arg(long, default_value = DEFAULT_DB)]
        db: String,
        #[arg(long, default_value = DEFAULT_CONFIG)]
        config: PathBuf,
        /// btrbk config, read to learn which series are still live
        #[arg(long, default_value = "/etc/btrbk/btrbk.conf")]
        btrbk_conf: PathBuf,
        /// Show the plan without deleting anything
        #[arg(long)]
        dry_run: bool,
    },
    /// Delete every snapshot containing files matching a path pattern
    Purge {
        /// Glob over the file path WITHIN a snapshot, e.g. '*id_rsa'
        path: String,
        #[arg(long, default_value = DEFAULT_DB)]
        db: String,
        #[arg(long, default_value = DEFAULT_CONFIG)]
        config: PathBuf,
        /// Show the plan without deleting anything
        #[arg(long)]
        dry_run: bool,
    },
    /// Re-index every mounted backup target; --rebuild discards the index first
    Reindex {
        /// Path to SQLite database
        #[arg(long, default_value = DEFAULT_DB)]
        db: String,
        /// Path to config.toml (for target mount points)
        #[arg(long, default_value = DEFAULT_CONFIG)]
        config: PathBuf,
        /// Discard the existing index and rebuild it from scratch. Required to
        /// clear spans referencing missing snapshots and to populate file series
        /// (bd DAS-Backup-Manager-opd, -lc9). Backup history is preserved.
        #[arg(long)]
        rebuild: bool,
    },
    /// Remove index rows for snapshots that no longer exist on disk
    Reconcile {
        /// Path to SQLite database
        #[arg(long, default_value = DEFAULT_DB)]
        db: String,
        /// Path to config.toml (for target mount points)
        #[arg(long, default_value = DEFAULT_CONFIG)]
        config: PathBuf,
        /// Report what would be removed without changing anything
        #[arg(long)]
        dry_run: bool,
        /// Drop all index rows recorded under a mount path that is no longer a
        /// configured target — e.g. one retired by a rename. Such rows can never
        /// be reconciled, because that root will never be mounted again
        /// (bd DAS-Backup-Manager-wl8). Refuses a root that IS configured.
        #[arg(long, value_name = "PATH")]
        forget_root: Option<String>,
        /// First delete spans whose endpoints name snapshots that do not exist.
        /// Required on an index carrying such rows, because foreign keys are
        /// enforced and they cannot be rewritten (bd DAS-Backup-Manager-opd).
        #[arg(long)]
        repair: bool,
    },
    /// Interactive setup wizard — configure backup sources, targets, and scheduling
    Setup(setup::SetupArgs),
    /// Config inspection and management
    Config {
        #[command(subcommand)]
        action: ConfigAction,
    },
    /// Run backup operations
    Backup {
        #[command(subcommand)]
        action: BackupAction,
    },
    /// Restore files or snapshots from backups
    Restore {
        #[command(subcommand)]
        action: RestoreAction,
    },
    /// Manage backup schedule
    Schedule {
        #[command(subcommand)]
        action: ScheduleAction,
    },
    /// Manage configured subvolumes
    Subvol {
        #[command(subcommand)]
        action: SubvolAction,
    },
    /// The installation's own recovery documents ([recovery_os].local_docs_dir)
    Docs {
        #[command(subcommand)]
        action: DocsAction,
    },
    /// Show backup system health — drive status, SMART, disk usage, growth trends
    Health {
        /// Path to config.toml
        #[arg(long, default_value = DEFAULT_CONFIG)]
        config: PathBuf,
    },
    /// The independent operating systems on the `role = "mirror"` recovery
    /// drives: read them (never write) and say when they fall behind the host
    /// or would run btrbk when booted
    ///
    /// EXIT CODE: 0 every inspected OS is current with no WARNING (or none is
    /// mounted), 1 at least one needs attention — STALE, or a WARNING that
    /// btrbk may run when it boots — 2 an OS root, the config or the state
    /// file could not be handled.
    RecoveryOs {
        #[command(subcommand)]
        action: RecoveryOsAction,
    },
    /// Scheduled BTRFS scrub of the DAS backup filesystems
    Scrub {
        #[command(subcommand)]
        action: ScrubAction,
    },
    /// RAID-1 targets: what the guard decided (bd DAS-Backup-Manager-su1b.11)
    Raid {
        #[command(subcommand)]
        action: RaidAction,
    },
    /// Subvolume drift detector — find source subvolumes that exist on disk
    /// but aren't backed up (or config entries for subvolumes that no longer
    /// exist)
    ///
    /// EXIT CODE: 0 means the check ran and found nothing, or it deferred
    /// because the singleton/maintenance lock was held (a backup or scrub is
    /// in progress, or another doctor run is already checking — never
    /// treated as a failure). 1 means DRIFT WAS FOUND: missing or stale
    /// subvolumes, or a declared pair a target holds no recent snapshot of
    /// (UNDELIVERED). This is a finding, not a malfunction — the check did its
    /// job — so das-backup-doctor.service carries SuccessExitStatus=1 and
    /// systemd does not mark the unit failed for it. 3 means at least one
    /// configured volume failed to mount/list while others were checked
    /// successfully, an attached target could not be verified, mounted or
    /// listed, or a volume the check mounted could not be unmounted again:
    /// those subvolumes or pairs went unexamined (or a volume was left
    /// mounted), which is an
    /// operational fault rather than a finding, so the unit DOES fail on it
    /// (and it outranks 1 when both occur). 2 means the check could not run
    /// at all: config load failure, lock I/O error, or every configured
    /// volume failed to mount or list (nothing was ever examined).
    Doctor {
        /// Run the subvolume drift check. Currently the only check this
        /// command performs — the flag exists so future checks can be
        /// selected individually without a breaking CLI change. Omitting it
        /// still runs the drift check today.
        #[arg(long)]
        check_drift: bool,
        /// Email a report via the configured SMTP settings, but only when
        /// drift or an error was found — a clean run stays silent even with
        /// this flag, so the weekly timer doesn't spam an all-clear every
        /// Sunday.
        #[arg(long)]
        email: bool,
        /// Path to config.toml
        #[arg(long, default_value = DEFAULT_CONFIG)]
        config: PathBuf,
    },
    /// Generate shell completions
    Completions {
        /// Shell to generate completions for
        shell: Shell,
    },
}

#[derive(Subcommand)]
enum ConfigAction {
    /// Print shell-sourceable KEY=VALUE pairs from config
    DumpEnv {
        /// Path to config.toml
        #[arg(long, default_value = DEFAULT_CONFIG)]
        config: PathBuf,
    },
    /// Pretty-print the current config
    Show {
        /// Path to config.toml
        #[arg(long, default_value = DEFAULT_CONFIG)]
        config: PathBuf,
    },
    /// Validate config and report issues
    Validate {
        /// Path to config.toml
        #[arg(long, default_value = DEFAULT_CONFIG)]
        config: PathBuf,
    },
    /// Open config in $EDITOR
    Edit {
        /// Path to config.toml
        #[arg(long, default_value = DEFAULT_CONFIG)]
        config: PathBuf,
    },
    /// Derive a recovery drive's configuration from the host's (no sources,
    /// every target kept with the booted drive first, email/scrub/boot off)
    DeriveRecovery {
        /// The host's config.toml
        #[arg(long, default_value = DEFAULT_CONFIG)]
        from: PathBuf,
        /// Filesystem UUID of the drive the OS booted from (a target's mount_uuid)
        #[arg(long)]
        booted_uuid: String,
        /// Write the derived TOML here instead of stdout
        #[arg(long)]
        out: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum BackupAction {
    /// Run the full backup pipeline (snapshot → send → boot archive → index → report)
    Run {
        /// Path to config.toml
        #[arg(long, default_value = DEFAULT_CONFIG)]
        config: PathBuf,
        /// Preview only — don't execute any operations
        #[arg(long)]
        dry_run: bool,
        /// Run a full backup instead of incremental
        #[arg(long)]
        full: bool,
        /// Source labels to back up (comma-separated). Default: every source
        #[arg(long, value_delimiter = ',')]
        sources: Vec<String>,
        /// Target labels to send to (comma-separated). Default: all mounted targets
        #[arg(long, value_delimiter = ',')]
        targets: Vec<String>,
    },
    /// Create snapshots without sending
    Snapshot {
        /// Path to config.toml
        #[arg(long, default_value = DEFAULT_CONFIG)]
        config: PathBuf,
        /// Source labels (comma-separated). Default: all
        #[arg(long, value_delimiter = ',')]
        sources: Vec<String>,
    },
    /// Send existing snapshots to targets
    Send {
        /// Path to config.toml
        #[arg(long, default_value = DEFAULT_CONFIG)]
        config: PathBuf,
        /// Target labels (comma-separated). Default: all mounted
        #[arg(long, value_delimiter = ',')]
        targets: Vec<String>,
    },
    /// Send the static subvolumes (`[[source.static]]`: read-only subvolumes somebody else made) to the primary targets, as they are
    Static {
        /// Path to config.toml
        #[arg(long, default_value = DEFAULT_CONFIG)]
        config: PathBuf,
        /// Show what would be sent and deleted — change nothing
        #[arg(long)]
        dry_run: bool,
    },
    /// Archive boot subvolumes on backup targets
    BootArchive {
        /// Path to config.toml
        #[arg(long, default_value = DEFAULT_CONFIG)]
        config: PathBuf,
    },
    /// Mount one RAID-1 target through the guard (bd DAS-Backup-Manager-su1b.10), for backup-run.sh, which holds the maintenance lock and hands it down (DAS_MAINTENANCE_LOCK_FD). Prints one line, `RAID GUARD: <STATUS>  (<detail>)`. EXIT CODE: 0 mounted (OK, WARN, SCRUB-OWED, REJOINED — this mount was the rejoin, the caller starts the owed scrub once it has let its locks go — DEGRADED; with --read-only also a read-only view of a split-brain member), 1 not mounted, 3 refused, 2 could not run.
    #[command(hide = true)]
    MountTarget {
        /// The target's label
        #[arg(long)]
        label: String,
        /// A read-only mount (`ro` added to [das].mount_opts) for a caller that persists nothing derived from what it reads (backup-verify.sh): the guard writes no record or witness, and a split-brain member may be read instead of refused (bd DAS-Backup-Manager-su1b.23, su1b.30)
        #[arg(long)]
        read_only: bool,
        /// Path to config.toml
        #[arg(long, default_value = DEFAULT_CONFIG)]
        config: PathBuf,
    },
    /// Clear what holds a target's filesystem, for backup-run.sh (bd DAS-Backup-Manager-su1b.12), under the maintenance lock handed down (DAS_MAINTENANCE_LOCK_FD). Without --leftover: a target's filesystem (RAID-1 or a single drive; the target needs a mount_uuid) mounted anywhere but its own path — every such mount, its origin and every process using it said; a process holding a file there open for writing is never signalled (REFUSED); readers get SIGTERM, 10 s, then SIGKILL; then each mount is unmounted. With --leftover: the busy mount an earlier job left at the target's own path, shown to be the target first; its holders are cleared the same way and the caller unmounts it. One line per mount, holder and signal, then `CLEAR TARGET: OK|REFUSED|CANNOT-RUN  (<detail>)`. EXIT CODE: 0 cleared, 3 refused, 2 could not run.
    #[command(hide = true)]
    ClearTarget {
        /// The target's label
        #[arg(long)]
        label: String,
        /// The mount an earlier job left at the target's own path
        #[arg(long)]
        leftover: bool,
        /// A dry run: say what would be stopped and unmounted, signal and unmount nothing; exit 0 if it would clear, 3 if it would refuse
        #[arg(long)]
        report_only: bool,
        /// Path to config.toml
        #[arg(long, default_value = DEFAULT_CONFIG)]
        config: PathBuf,
    },
    /// At the end of backup-run.sh's run, before it unmounts a RAID-1 target it mounted through the guard (bd DAS-Backup-Manager-su1b.14): a member the kernel shows missing, or a view that cannot be read, is recorded as a degraded period on the members present. Under the maintenance lock handed down (DAS_MAINTENANCE_LOCK_FD). Prints one line, `RAID CHECK: <STATUS>  (<detail>)`, STATUS OK, RECORDED or WARN. EXIT CODE: 0 checked, 2 could not run.
    #[command(hide = true)]
    RaidCheck {
        /// The target's label
        #[arg(long)]
        label: String,
        /// Path to config.toml
        #[arg(long, default_value = DEFAULT_CONFIG)]
        config: PathBuf,
    },
    /// Print the boot subvolumes a full run refreshes, with their btrbk snapshot names and target subdirectories (tab-separated; read by backup-run.sh)
    BootPlan {
        /// Path to config.toml
        #[arg(long, default_value = DEFAULT_CONFIG)]
        config: PathBuf,
    },
    /// Show the last backup report
    Report {
        /// Path to SQLite database
        #[arg(long, default_value = DEFAULT_DB)]
        db: String,
        /// Number of recent runs to show
        #[arg(long, default_value = "10")]
        limit: usize,
    },
    /// Record a completed backup run in the database (for use by backup-run.sh)
    RecordRun {
        /// Path to SQLite database
        #[arg(long, default_value = DEFAULT_DB)]
        db: String,
        /// Whether the backup succeeded
        #[arg(long)]
        success: bool,
        /// Backup mode
        #[arg(long, default_value = "incremental", value_parser = ["incremental", "full"])]
        mode: String,
        /// Number of snapshots created (required unless --counts-unknown)
        #[arg(long, required_unless_present = "counts_unknown")]
        snaps_created: Option<u64>,
        /// Number of snapshots sent to targets (required unless --counts-unknown)
        #[arg(long, required_unless_present = "counts_unknown")]
        snaps_sent: Option<u64>,
        /// The run could not count its snapshots: record both counts as
        /// unknown (NULL), never as a number
        #[arg(long, conflicts_with_all = ["snaps_created", "snaps_sent"])]
        counts_unknown: bool,
        /// Bytes sent to targets (required unless --bytes-unknown)
        #[arg(long, required_unless_present = "bytes_unknown")]
        bytes_sent: Option<u64>,
        /// The run could not measure what it sent (a target read before btrbk
        /// and not after): record it as unknown (NULL), never as 0
        #[arg(long, conflicts_with = "bytes_sent")]
        bytes_unknown: bool,
        /// Duration in seconds
        #[arg(long, default_value = "0")]
        duration_secs: u64,
        /// Error messages (newline-separated string)
        #[arg(long, default_value = "")]
        errors: String,
    },
}

// Every `restore` command waits for the DAS maintenance lock before it mounts
// the targets (exit 75 with --no-wait while it is held).
#[derive(Subcommand)]
enum RestoreAction {
    /// Restore specific files from a snapshot
    File {
        /// Path to the snapshot directory
        snapshot: PathBuf,
        /// Destination directory for restored files
        dest: PathBuf,
        /// File paths relative to snapshot root
        #[arg(required = true)]
        files: Vec<String>,
        /// Path to config.toml (for auto-mounting targets)
        #[arg(long, default_value = DEFAULT_CONFIG)]
        config: PathBuf,
        /// Do not wait for the DAS maintenance lock: while a backup, scrub or
        /// other job holds it, exit 75 at once without mounting anything
        #[arg(long)]
        no_wait: bool,
    },
    /// Restore an entire snapshot (btrfs send/receive or recursive copy)
    Snapshot {
        /// Path to the snapshot directory
        snapshot: PathBuf,
        /// Destination directory
        dest: PathBuf,
        /// Path to config.toml (for auto-mounting targets)
        #[arg(long, default_value = DEFAULT_CONFIG)]
        config: PathBuf,
        /// Do not wait for the DAS maintenance lock: while a backup, scrub or
        /// other job holds it, exit 75 at once without mounting anything
        #[arg(long)]
        no_wait: bool,
    },
    /// Browse files in a snapshot directory
    Browse {
        /// Path to the snapshot directory
        snapshot: PathBuf,
        /// Optional subdirectory prefix to browse
        #[arg(long)]
        prefix: Option<String>,
        /// Path to config.toml (for auto-mounting targets)
        #[arg(long, default_value = DEFAULT_CONFIG)]
        config: PathBuf,
        /// Do not wait for the DAS maintenance lock: while a backup, scrub or
        /// other job holds it, exit 75 at once without mounting anything
        #[arg(long)]
        no_wait: bool,
    },
}

#[derive(Subcommand)]
enum ScheduleAction {
    /// Show the current backup schedule
    Show {
        /// Path to config.toml
        #[arg(long, default_value = DEFAULT_CONFIG)]
        config: PathBuf,
    },
    /// Update schedule settings (incremental time, full schedule, delay)
    Set {
        /// Path to config.toml
        #[arg(long, default_value = DEFAULT_CONFIG)]
        config: PathBuf,
        /// Incremental backup time (HH:MM)
        #[arg(long)]
        incremental: Option<String>,
        /// Full backup schedule ("Day HH:MM", e.g., "Sun 04:00")
        #[arg(long)]
        full: Option<String>,
        /// Randomized delay in minutes
        #[arg(long)]
        delay: Option<u32>,
    },
    /// Enable scheduled backups
    Enable {
        /// Path to config.toml
        #[arg(long, default_value = DEFAULT_CONFIG)]
        config: PathBuf,
    },
    /// Disable scheduled backups
    Disable {
        /// Path to config.toml
        #[arg(long, default_value = DEFAULT_CONFIG)]
        config: PathBuf,
    },
    /// Show next scheduled backup time
    Next {
        /// Path to config.toml
        #[arg(long, default_value = DEFAULT_CONFIG)]
        config: PathBuf,
    },
}

#[derive(Subcommand)]
enum DocsAction {
    /// Fill each marked subvolume list and table in the local documents
    ///
    /// A list is the text between `<!-- btrdasd:subvolumes source=<label>
    /// [under=<path>] -->` and `<!-- /btrdasd:subvolumes -->`, each on a line
    /// of its own, filled from config.toml. A table is the text between
    /// `<!-- btrdasd:subvolume-table volume=<path> [under=<path>] [level=top]
    /// -->` and `<!-- /btrdasd:subvolume-table -->`, filled from config.toml
    /// and the live btrfs mounts (findmnt, read only). A filesystem block
    /// (`btrdasd:filesystem volume=<path>`) holds that volume's devices and
    /// usage in whole GiB (btrfs filesystem show/df, lsblk; needs root). With
    /// `target=<label>` in place of `volume=`, it holds a backup target's: read
    /// only while that target is already mounted with its configured UUID (this
    /// command never mounts one), and left as it was while it is not. A device
    /// inventory (`btrdasd:devices`) lists the disks of every configured source
    /// volume and target, and is left as it was while any target is not
    /// mounted. The
    /// installed guide templates (--templates) are rendered into the directory
    /// first: each `{{name}}` is filled from config.toml or a read-only probe,
    /// and one nothing supplies becomes the blank `[FILL IN: name]`. Exit 0: done (or, with --check, all current); 1: --check
    /// found a document that would change; 2: a document was refused (left as
    /// it was) or the refresh could not run.
    Refresh {
        /// Path to config.toml
        #[arg(long, default_value = DEFAULT_CONFIG)]
        config: PathBuf,
        /// The documents' directory (default: [recovery_os].local_docs_dir, as resolved for provision)
        #[arg(long)]
        dir: Option<PathBuf>,
        /// The installed guide templates to render into the directory (default:
        /// /usr/share/das-backup/docs when it exists)
        #[arg(long)]
        templates: Option<PathBuf>,
        /// Say what would change, write nothing
        #[arg(long)]
        check: bool,
    },
}

#[derive(Subcommand)]
enum SubvolAction {
    /// List all configured subvolumes across all sources
    List {
        /// Path to config.toml
        #[arg(long, default_value = DEFAULT_CONFIG)]
        config: PathBuf,
    },
    /// Add a subvolume to a source
    Add {
        /// Source label to add the subvolume to
        source: String,
        /// Subvolume name (e.g., "@home")
        name: String,
        /// Path to config.toml
        #[arg(long, default_value = DEFAULT_CONFIG)]
        config: PathBuf,
    },
    /// Remove a subvolume from a source
    Remove {
        /// Source label
        source: String,
        /// Subvolume name
        name: String,
        /// Path to config.toml
        #[arg(long, default_value = DEFAULT_CONFIG)]
        config: PathBuf,
    },
    /// Adopt subvolumes that exist and are not excluded, retire entries
    /// whose subvolume is gone. Expects the source volumes to be mounted.
    Sync {
        /// Path to config.toml
        #[arg(long, default_value = DEFAULT_CONFIG)]
        config: PathBuf,
        /// Print what would change and write nothing
        #[arg(long)]
        dry_run: bool,
        /// With --dry-run: also write the btrbk.conf the real run would leave
        /// into PATH, an existing file (never created; a symlink is refused).
        /// `backup-run.sh --dryrun` points `btrbk dryrun` at it
        #[arg(long, requires = "dry_run", value_name = "PATH")]
        render_btrbk_conf: Option<PathBuf>,
        /// The index database the subvolume coverage check compares with
        #[arg(long, default_value = DEFAULT_DB)]
        db: PathBuf,
        /// Compare subvolume coverage with the last recorded backup run AND
        /// record this check (backup runs only; without it the comparison
        /// is printed and nothing is written)
        #[arg(long, conflicts_with = "dry_run")]
        record_coverage: bool,
    },
    /// The subvolume/target pairs no longer backed up: list them, or accept
    /// one that was dropped on purpose so it stops being reported
    Coverage {
        #[command(subcommand)]
        action: CoverageAction,
    },
    /// Delete the backups of retired subvolumes that are past their window.
    /// Expects the targets to be mounted. Exits 0 when nothing failed, 1 on a
    /// failure, 2 when it could not run, 4 when nothing was deleted only
    /// because the last recorded backup run is more than 7 days old.
    Expire {
        /// Path to config.toml
        #[arg(long, default_value = DEFAULT_CONFIG)]
        config: PathBuf,
        /// Path to SQLite database
        #[arg(long, default_value = DEFAULT_DB)]
        db: PathBuf,
        /// Print what would be deleted and delete nothing
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Subcommand)]
enum CoverageAction {
    /// Stop reporting dropped subvolume/target pairs: each leaves the
    /// coverage record and is kept in its accept log. Only a pair reported
    /// as no longer backed up can be accepted; one that is backed up again
    /// later and dropped again is reported again.
    ///
    /// EXIT CODE: 0 accepted, 1 nothing reported as dropped matched (nothing
    /// changed), 2 the database could not be read or holds no coverage
    /// record yet
    Accept {
        /// The volume, as the report's accept line names it
        #[arg(required_unless_present = "all", conflicts_with = "all")]
        volume: Option<String>,
        /// The subvolume (`.` for the volume's top level)
        #[arg(required_unless_present = "all", conflicts_with = "all")]
        subvolume: Option<String>,
        /// Accept only the pair sent to this target
        #[arg(long, conflicts_with = "all", value_name = "LABEL")]
        target: Option<String>,
        /// Accept every pair reported as no longer backed up
        #[arg(long)]
        all: bool,
        /// Path to SQLite database
        #[arg(long, default_value = DEFAULT_DB)]
        db: PathBuf,
    },
    /// Print the pairs no longer backed up and the accept log
    ///
    /// EXIT CODE: 0 printed (also when there is no record yet), 2 the
    /// database could not be read
    List {
        /// Path to SQLite database
        #[arg(long, default_value = DEFAULT_DB)]
        db: PathBuf,
    },
}

#[derive(Subcommand)]
enum RecoveryOsAction {
    /// Read one recovery OS root (the drive's `@`) and print its block
    Inspect {
        /// The OS root, e.g. /mnt/backup-<label>/@
        #[arg(long)]
        root: PathBuf,
        /// Name to print for the drive
        #[arg(long)]
        label: String,
        /// Path to config.toml (for [recovery_os] max_age_days and package)
        #[arg(long, default_value = DEFAULT_CONFIG)]
        config: PathBuf,
    },
    /// Read every mounted `role = "mirror"` target's OS and print the
    /// RECOVERY OS report section; unmounted ones print `not mounted`
    Status {
        /// Path to config.toml
        #[arg(long, default_value = DEFAULT_CONFIG)]
        config: PathBuf,
        /// Record each inspected drive's reading here (atomically, mode 0644)
        /// for `btrdasd health`; a drive not mounted keeps its earlier record
        #[arg(long, value_name = "PATH")]
        state_file: Option<PathBuf>,
        /// A dry run (backup-run.sh --dryrun passes it): another program's
        /// mount of a drive's ESP is said ("would unmount", "would stop"),
        /// never taken down, and that ESP is not read
        #[arg(long)]
        report_only: bool,
    },
    /// Mount the recovery drives, read their OSes, record them in the state
    /// file a backup run writes, and unmount — what a backup does for them,
    /// without the backup: after a VM session, so the next unattended one is
    /// not refused for a record made before it ended
    ///
    /// Takes the backup lock, then the DAS maintenance lock, neither waited
    /// for. Unmounts exactly what it mounted.
    ///
    /// EXIT CODE: 0 every drive asked for was recorded (a STALE drive or a
    /// WARNING is a finding, printed, not a failure), 1 could not start (an
    /// unknown label, or a target that is no recovery drive, refused before
    /// any lock; the config; a lock that could not be taken), 3 it began and
    /// a drive did not mount, was not the filesystem it must be, could not be
    /// read or recorded, or was left mounted, 75 a backup, a scrub or another
    /// job holds a lock — nothing was mounted.
    Record {
        /// Path to config.toml
        #[arg(long, default_value = DEFAULT_CONFIG)]
        config: PathBuf,
        /// The recovery drives to record, by target label; none means every
        /// `role = "mirror"` target
        #[arg(value_name = "LABEL")]
        labels: Vec<String>,
    },
    /// Internal: hold a whole recovery disk open with O_EXCL until SIGTERM,
    /// SIGINT or SIGHUP, so the host cannot mount any partition of it while
    /// the recovery-os-updater VM may have it (started by recovery-os-vm.sh)
    ///
    /// Prints one line, `held <path> pid <pid>`, once the claim is in place.
    /// EXIT CODE: 0 released by one of those signals, 2 refused (not a block
    /// device, in use, any other open error, or `--json`).
    #[command(hide = true)]
    HoldDisk {
        /// The whole disk, e.g. /dev/disk/by-id/ata-<model>_<serial>
        #[arg(long, value_name = "PATH")]
        device: PathBuf,
    },
    /// Clear every mount another program made of a recovery drive's partitions (bd DAS-Backup-Manager-eg4j.19), for recovery-os-vm.sh, under the maintenance lock handed down (DAS_MAINTENANCE_LOCK_FD). The drive is the target's configured serial; every partition of it, and the disk itself, is looked for in the mount table. Each mount, its origin and every process using it is said; a process holding a file there open for writing is never signalled (REFUSED); readers get SIGTERM, 10 s, then SIGKILL; then each mount is unmounted, deepest first, and the table read again. One line per mount, holder and signal, then `CLEAR DRIVE: OK|REFUSED|CANNOT-RUN  (<detail>)`. EXIT CODE: 0 cleared, 3 refused, 2 could not run.
    #[command(hide = true)]
    ClearDrive {
        /// The recovery target's label
        #[arg(long)]
        label: String,
        /// A dry run: say what would be stopped and unmounted, signal and unmount nothing; exit 0 if it would clear, 3 if it would refuse
        #[arg(long)]
        report_only: bool,
        /// Path to config.toml
        #[arg(long, default_value = DEFAULT_CONFIG)]
        config: PathBuf,
    },
}

#[derive(Subcommand)]
enum RaidAction {
    /// Make the drive present the history of a RAID-1 target the guard refuses
    /// for split brain (its other drive is dead), giving up what only the
    /// absent drive holds. Root only. Shows what the present drive holds and
    /// what is given up, then asks for the target's label, typed exactly, at
    /// a terminal; there is no --yes. The absent drive is refused from then
    /// on, alone or beside the other, until it is wiped or removed from the
    /// filesystem.
    ///
    /// EXIT CODE: 0 accepted, 1 refused or not accepted (nothing changed,
    /// unless it says the record was half written), 75 a backup, scrub or
    /// configuration edit holds the locks.
    Accept {
        /// The target's label
        label: String,
        /// Path to config.toml
        #[arg(long, default_value = DEFAULT_CONFIG)]
        config: PathBuf,
        /// Path to the SQLite database (backup history; the accept log)
        #[arg(long, default_value = DEFAULT_DB)]
        db: PathBuf,
    },
}

#[derive(Subcommand)]
enum ScrubAction {
    /// Run a full scrub pass now — locks, mount, `btrfs scrub`, unmount,
    /// report — the same path the scheduled systemd timer uses.
    ///
    /// This runs even when [scrub].enabled = false in config.toml: that flag
    /// only gates whether the *scheduled* timer fires, never a direct
    /// invocation of this command — a manual run is exactly the intended use
    /// of a temporarily-disabled schedule (testing, or scrubbing on demand).
    /// A warning is printed when this happens so it is never silent.
    ///
    /// EXIT CODE: 0 means the pass RAN (scrubbing was attempted on at least
    /// one target), regardless of what it found — per-FS errors, aborted
    /// scrubs, and unmount problems are reported via the FAILURE email and
    /// `btrdasd health` Critical escalation, never via this exit code.
    /// Nonzero means the pass could NOT run at all (config load failure,
    /// lock IO error, or every target unresolvable/unmountable before any
    /// scrub was attempted). This split exists so a Sentinel-monitored
    /// systemd unit never retry-loops a real multi-hour scrub over and over
    /// on failing hardware just because it found damage (bd
    /// DAS-Backup-Manager-18p) — only genuine can't-even-start failures,
    /// which fail in seconds, trip the unit into `failed` state.
    Run {
        /// Path to config.toml
        #[arg(long, default_value = DEFAULT_CONFIG)]
        config: PathBuf,
    },
    /// Show the last scrub result for every configured scrub target
    ///
    /// Resolved by filesystem UUID, never by mount path, so this works while
    /// the DAS filesystems are unmounted. Reads the engine's persisted state
    /// (/var/lib/das-backup/scrub-state.json) when available, falling back to
    /// the raw btrfs record (/var/lib/btrfs/scrub.status.<fsuuid>) for a
    /// filesystem that has scrub history predating this CLI. A target with
    /// neither source is reported as "never scrubbed", not an error.
    Status {
        /// Path to config.toml
        #[arg(long, default_value = DEFAULT_CONFIG)]
        config: PathBuf,
    },
    /// Cancel the filesystem currently being scrubbed
    ///
    /// Manual operator action only — the scrub interlock never cancels a
    /// pass automatically. Finds the actively-scrubbing filesystem via the
    /// engine's lock and live kernel state, then issues
    /// `btrfs scrub cancel` against it. A no-op (clean exit) when no scrub
    /// is running.
    Cancel {
        /// Path to config.toml
        #[arg(long, default_value = DEFAULT_CONFIG)]
        config: PathBuf,
    },
    /// Pause the running scrub pass so it can resume later (root)
    ///
    /// Leaves a pause request (/run/das-scrub-pause) and claims the DAS
    /// maintenance lock as a backup does: the pass stops its scrub resumably
    /// (btrfs keeps the position), unmounts, records the filesystem `paused`
    /// and ends with exit 0, so das-scrub.service ends inactive, not failed.
    /// Waits up to 240 s for the pass to end. No pass running: nothing to do,
    /// exit 0. A pass that does not answer in time: exit 1, the request left
    /// in place so it pauses at its next look. Kills nothing. While the
    /// request is in place a pass that starts (the timer) does not run.
    Pause,
    /// Lift a pause and start the scrub pass again (root)
    ///
    /// Removes the pause request and starts das-scrub.service (the unit the
    /// timer starts, `systemctl start --no-block`), which resumes a
    /// filesystem whose btrfs record is resumable. A pass already running:
    /// says so and changes nothing, exit 0.
    Resume,
}

// ---------------------------------------------------------------------------
// Scrub CLI helpers
// ---------------------------------------------------------------------------

/// Combined view of one configured scrub target, as shown by
/// `btrdasd scrub status`.
///
/// Two sources are consulted, in order: the engine's own
/// `scrub-state.json` (richer — carries `last_success_epoch` and engine-level
/// errors), falling back to the raw `/var/lib/btrfs/scrub.status.<fsuuid>`
/// record for a filesystem whose scrub history predates this CLI or the
/// state file. Everything is resolved by filesystem UUID, never by mount
/// path — see the `scrub` module docs for why that matters.
struct ScrubTargetView {
    label: String,
    fsuuid: Option<String>,
    resolve_error: Option<String>,
    /// "state", "btrfs", "never", "unresolved", or "error".
    source: &'static str,
    outcome: Option<String>,
    ok: Option<bool>,
    last_success_epoch: Option<i64>,
    finished_epoch: Option<i64>,
    duration_secs: Option<u64>,
    bytes_scrubbed: Option<u64>,
    /// The attempt's bytes and counters were never read (bd
    /// DAS-Backup-Manager-su1b.22): shown as `unknown`, never as a 0.
    figures_unknown: bool,
    /// The attempt ended with its duration never measured (bd su1b.35).
    duration_unknown: bool,
    counters_summary: Option<String>,
    /// Extra error detail for the "error" source (a read failure that is
    /// neither "state entry present" nor "no record at all").
    detail: Option<String>,
}

impl ScrubTargetView {
    fn new(label: &str) -> Self {
        Self {
            label: label.to_string(),
            fsuuid: None,
            resolve_error: None,
            source: "unresolved",
            outcome: None,
            ok: None,
            last_success_epoch: None,
            finished_epoch: None,
            duration_secs: None,
            bytes_scrubbed: None,
            figures_unknown: false,
            duration_unknown: false,
            counters_summary: None,
            detail: None,
        }
    }

    fn status_word(&self) -> &'static str {
        match self.source {
            "unresolved" => "UNRESOLVED",
            "never" => "NEVER SCRUBBED",
            "error" => "ERROR",
            _ => match (self.ok, self.outcome.as_deref()) {
                (_, Some("running")) => "RUNNING",
                (_, Some("yielded")) => "YIELDED",
                (_, Some("paused")) => "PAUSED",
                (_, Some("interrupted")) => "INTERRUPTED",
                (Some(true), _) => "OK",
                (None, Some("finished")) => "UNPROVEN",
                (Some(false), Some("aborted")) => "ABORTED",
                (Some(false), Some("canceled")) => "CANCELED",
                (Some(false), Some("finished")) => "ERRORS",
                _ => "FAILED",
            },
        }
    }

    fn age_days(&self, now_epoch: i64) -> Option<i64> {
        self.last_success_epoch
            .map(|t| (now_epoch - t).max(0) / 86_400)
    }
}

/// Run a CLI read-modify-write of config.toml holding the backup singleton, as
/// the helper's edits do, so it cannot lose a write to a backup's subvolume
/// sync or to setup. Held by another: say so and exit 75, nothing read or
/// written (bd DAS-Backup-Manager-olyo).
fn edit_config_cli<T>(
    edit: impl FnOnce() -> Result<T, Box<dyn std::error::Error>>,
) -> Result<T, Box<dyn std::error::Error>> {
    use buttered_dasd::btrbk_conf::{ConfigEdit, edit_config_under_backup_lock};
    match edit_config_under_backup_lock(&buttered_dasd::backup::config_edit_lock_path(), edit)? {
        ConfigEdit::Done(result) => result,
        ConfigEdit::Busy(line) => {
            eprintln!("{line}");
            std::process::exit(75);
        }
    }
}

/// The backup singleton for a `subvol sync` or `subvol expire`, which
/// read-modify-write config.toml (and, for expire, delete), taken before
/// either reads anything (bd DAS-Backup-Manager-5237.9). `backup-run.sh` runs
/// both while it holds the singleton and hands its hold down
/// (`DAS_BACKUP_LOCK_FD`), proven before it is used; a refused hand-down
/// exits 1, never runs unlocked. A hand run takes it itself, recorded as a
/// config edit so a backup that meets it waits for it; held by another, the
/// busy line and exit 75, nothing read or written.
fn singleton_for_subvol_cli() -> buttered_dasd::backup::SingletonHeld {
    use buttered_dasd::backup::{DELEGATED_SINGLETON_FD_ENV, SingletonHeld};
    use buttered_dasd::btrbk_conf::{CONFIG_EDIT_JOB, config_busy_line};
    let path = buttered_dasd::backup::config_edit_lock_path();
    let delegated = std::env::var_os(DELEGATED_SINGLETON_FD_ENV);
    match SingletonHeld::handed_down_or_taken(&path, delegated.as_deref(), CONFIG_EDIT_JOB) {
        Ok(Some(held)) => held,
        Ok(None) => {
            eprintln!("{}", config_busy_line(&path));
            std::process::exit(75);
        }
        Err(e) => {
            eprintln!("Error: {e}");
            std::process::exit(1);
        }
    }
}

fn now_epoch_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// The status line of a pass paused for a backup: whom it yielded to and,
/// when recorded, at what local time. An unrecorded time is left out, never
/// shown as one derived from 0.
fn yielded_detail(attempt: &scrub::AttemptState) -> String {
    let holder = attempt
        .yielded_to
        .as_deref()
        .filter(|h| !h.is_empty())
        .unwrap_or("a backup");
    let at = attempt
        .yielded_epoch
        .and_then(buttered_dasd::caldate::local_datetime)
        .map(|t| format!(" at {}", t.chars().skip(11).take(5).collect::<String>()))
        .unwrap_or_default();
    format!("yielded to {holder}{at}, resumes when it finishes")
}

/// The status line of a scrub paused by hand (bd DAS-Backup-Manager-su1b.15):
/// since when and by whom, as the `paused` record says.
fn paused_detail(attempt: &scrub::AttemptState) -> String {
    let since = attempt
        .yielded_epoch
        .and_then(buttered_dasd::caldate::local_datetime)
        .map(|t| format!(" since {t}"))
        .unwrap_or_default();
    let by = attempt
        .yielded_to
        .as_deref()
        .filter(|h| !h.is_empty())
        .map(|h| format!(" by {h}"))
        .unwrap_or_default();
    format!("paused{since}{by}; `btrdasd scrub resume` resumes it")
}

/// Build one target's status view. `state` is the already-loaded engine
/// state (or `None` if it could not be loaded at all — a warning about that
/// is the caller's job, once, not per-target).
fn build_scrub_target_view(
    config: &Config,
    label: &str,
    state: Option<&scrub::ScrubState>,
) -> ScrubTargetView {
    let mut view = ScrubTargetView::new(label);

    let fsuuid = match scrub::resolve_target_fsuuid(config, label) {
        Ok(u) => u,
        Err(e) => {
            view.resolve_error = Some(e);
            return view;
        }
    };
    view.fsuuid = Some(fsuuid.clone());

    if let Some(fs) = state.and_then(|s| s.filesystems.get(&fsuuid)) {
        view.source = "state";
        view.outcome = Some(fs.last_attempt.effective_outcome());
        view.last_success_epoch = fs.proven_success_epoch();
        if fs.last_attempt.is_in_progress() {
            // Written before the scrub began, or when it paused for a backup
            // (bd DAS-Backup-Manager-su1b.2): it has no result yet, and the
            // figures of the pass before it must not pass for this one's.
            let live = fs.last_attempt.is_live();
            view.ok = if live { None } else { Some(false) };
            if live && fs.last_attempt.outcome == "yielded" {
                view.detail = Some(yielded_detail(&fs.last_attempt));
            }
        } else if fs.last_attempt.outcome == "paused" {
            // Paused by hand (bd DAS-Backup-Manager-su1b.15): no result yet,
            // and not a failure either.
            view.ok = None;
            view.detail = Some(paused_detail(&fs.last_attempt));
            view.duration_secs = fs.last_attempt.known_duration();
            view.duration_unknown = view.duration_secs.is_none();
            take_attempt_figures(&mut view, &fs.last_attempt);
        } else {
            view.ok = (!fs.last_attempt.is_unproven()).then_some(fs.last_attempt.ok);
            view.finished_epoch = Some(fs.last_attempt.finished_epoch);
            view.duration_secs = fs.last_attempt.known_duration();
            view.duration_unknown = view.duration_secs.is_none();
            take_attempt_figures(&mut view, &fs.last_attempt);
        }
        return view;
    }

    // No entry in the engine's state (it may not exist at all yet) — fall
    // back to the raw btrfs record, which can hold real history from before
    // this CLI existed.
    match scrub::read_scrub_status(&fsuuid) {
        Ok(record) => {
            view.source = "btrfs";
            view.outcome = Some(record.outcome().as_str().to_string());
            view.ok = (!record.is_unproven()).then_some(record.is_clean());
            view.finished_epoch = Some(record.finished_epoch());
            if record.is_clean() {
                view.last_success_epoch = Some(record.finished_epoch());
            }
            view.duration_secs = Some(record.duration_secs());
            view.bytes_scrubbed = Some(record.bytes_scrubbed());
            view.counters_summary = Some(record.counters().summary());
        }
        Err(scrub::ScrubError::StatusMissing { .. }) => {
            view.source = "never";
        }
        Err(e) => {
            view.source = "error";
            view.detail = Some(e.to_string());
        }
    }
    view
}

/// The attempt's bytes and counters, or that they were never read.
fn take_attempt_figures(view: &mut ScrubTargetView, attempt: &scrub::AttemptState) {
    view.figures_unknown = attempt.counters_unknown;
    view.bytes_scrubbed = (!attempt.counters_unknown).then_some(attempt.bytes_scrubbed);
    view.counters_summary = Some(attempt.counters_summary());
}

/// Build the status view for every configured scrub target, in config order.
/// Returns a warning string when the engine state file exists but could not
/// be parsed — the per-target views still get built from the btrfs fallback.
fn gather_scrub_status(config: &Config) -> (Vec<ScrubTargetView>, Option<String>) {
    let (state, warning) = match scrub::load_state() {
        Ok(s) => (Some(s), None),
        Err(e) => (None, Some(format!("could not read scrub state: {e}"))),
    };
    let views = config
        .scrub_target_labels()
        .iter()
        .map(|label| build_scrub_target_view(config, label, state.as_ref()))
        .collect();
    (views, warning)
}

/// Format a duration in seconds as `HHhMMm` (mirrors `scrub::format_duration`,
/// which is private to that module).
fn format_duration_secs(secs: u64) -> String {
    let hours = secs / 3600;
    let mins = (secs % 3600) / 60;
    if hours > 0 {
        format!("{hours}h {mins}m")
    } else {
        format!("{mins}m {}s", secs % 60)
    }
}

/// Render `btrdasd scrub status` as a human-readable table.
fn format_scrub_status(views: &[ScrubTargetView], config: &Config) -> String {
    let now = now_epoch_secs();
    let thin = "-".repeat(70);
    let mut out = String::new();
    // The job, when it was read (local time with its zone), then what needs
    // a look, set apart from the table that follows (spec 2026-11-27).
    out.push_str(&format!(
        "━━ btrdasd scrub status — {} ━━\n\n",
        buttered_dasd::caldate::local_stamp(now).unwrap_or_else(|| format!("epoch {now}"))
    ));
    let needs: Vec<_> = views
        .iter()
        .filter(|v| scrub_status_class(v.status_word()) != "OK")
        .collect();
    if !needs.is_empty() {
        out.push_str("── NEEDS ATTENTION ──\n");
        let w = views
            .iter()
            .map(|v| v.label.chars().count())
            .max()
            .unwrap_or(0);
        for v in needs {
            out.push_str(&format!(
                "  {:<8}{:<w$} {}\n",
                scrub_status_class(v.status_word()),
                v.label,
                scrub_status_reason(v)
            ));
        }
        out.push('\n');
    }
    out.push_str(&format!(
        "{:<24} {:<15} {:>6} {:>12} {:>10}\n",
        "Target", "Status", "Age", "Bytes", "Duration"
    ));
    out.push_str(&format!("{thin}\n"));
    for v in views {
        let age = v
            .age_days(now)
            .map(|d| format!("{d}d"))
            .unwrap_or_else(|| "-".to_string());
        let bytes = if v.figures_unknown {
            scrub::UNKNOWN.to_string()
        } else {
            v.bytes_scrubbed
                .map(buttered_dasd::report::format_bytes)
                .unwrap_or_else(|| "-".to_string())
        };
        let duration = v
            .duration_secs
            .map(format_duration_secs)
            .unwrap_or_else(|| {
                if v.duration_unknown {
                    scrub::UNKNOWN.to_string()
                } else {
                    "-".to_string()
                }
            });
        out.push_str(&format!(
            "{:<24} {:<15} {:>6} {:>12} {:>10}\n",
            v.label,
            v.status_word(),
            age,
            bytes,
            duration
        ));
        let detail = v
            .resolve_error
            .as_deref()
            .or(v.detail.as_deref())
            .unwrap_or("");
        out.push_str(&format!(
            "    uuid={} source={} outcome={} errors={}{}\n",
            v.fsuuid.as_deref().unwrap_or("<unresolved>"),
            v.source,
            v.outcome.as_deref().unwrap_or("<none>"),
            v.counters_summary.as_deref().unwrap_or("-"),
            if detail.is_empty() {
                String::new()
            } else {
                format!(" ({detail})")
            }
        ));
    }
    out.push_str(&format!(
        "\nwarn_age_days={} fail_age_days={} (age is measured against last_success_epoch)\n",
        config.scrub.warn_age_days, config.scrub.fail_age_days
    ));
    // One row per filesystem, status first, the reason in a clause.
    out.push_str(&format!("\nRESULT\n{thin}\n"));
    let w = views
        .iter()
        .map(|v| v.label.chars().count())
        .max()
        .unwrap_or(0);
    for v in views {
        out.push_str(&format!(
            "  {:<6}{:<w$} {}\n",
            scrub_status_class(v.status_word()),
            v.label,
            scrub_status_reason(v)
        ));
    }
    out
}

/// How a status word reads in the attention and RESULT blocks: `OK` (clean,
/// or a scrub running now), `WARN` (never scrubbed, paused or yielded: not a
/// failure) or `FAIL` (anything else).
fn scrub_status_class(word: &str) -> &'static str {
    match word {
        "OK" | "RUNNING" => "OK",
        "NEVER SCRUBBED" | "PAUSED" | "YIELDED" | "UNPROVEN" => "WARN",
        _ => "FAIL",
    }
}

/// One clause for a filesystem's row: its status word and what the table's
/// detail line says (the outcome, the error counts, or why it has none).
fn scrub_status_reason(v: &ScrubTargetView) -> String {
    let detail = v
        .resolve_error
        .as_deref()
        .or(v.detail.as_deref())
        .unwrap_or("");
    format!(
        "{} (outcome {}, errors {}{}{})",
        v.status_word(),
        v.outcome.as_deref().unwrap_or("<none>"),
        v.counters_summary.as_deref().unwrap_or("-"),
        if detail.is_empty() { "" } else { "; " },
        detail
    )
}

/// Render one target's status view as a single JSON object. Every string
/// goes through serde_json, so a control character in a label, an outcome or
/// an error text is escaped (bd DAS-Backup-Manager-4kd); the key order is
/// the one this command has always printed, a new key going last.
fn scrub_target_json(v: &ScrubTargetView) -> String {
    let text = |s: &str| serde_json::Value::from(s).to_string();
    let opt_text = |s: Option<&str>| s.map_or("null".to_string(), text);
    format!(
        "{{\"label\":{},\"fsuuid\":{},\"source\":{},\"status\":{},\"outcome\":{},\"ok\":{},\"last_success_epoch\":{},\"finished_epoch\":{},\"duration_secs\":{},\"bytes_scrubbed\":{},\"resolve_error\":{},\"figures_unknown\":{}}}",
        text(&v.label),
        opt_text(v.fsuuid.as_deref()),
        text(v.source),
        text(v.status_word()),
        opt_text(v.outcome.as_deref()),
        v.ok.map_or("null".to_string(), |b| b.to_string()),
        v.last_success_epoch
            .map_or("null".to_string(), |e| e.to_string()),
        v.finished_epoch
            .map_or("null".to_string(), |e| e.to_string()),
        v.duration_secs
            .map_or("null".to_string(), |d| d.to_string()),
        v.bytes_scrubbed
            .map_or("null".to_string(), |b| b.to_string()),
        opt_text(v.resolve_error.as_deref()),
        v.figures_unknown,
    )
}

/// Find the configured scrub target whose mount is verified — by filesystem
/// UUID, not just by path — as currently undergoing a live scrub, if any.
///
/// Pure (no locks, no side effects): deliberately separated from
/// `cancel_running_scrub` so the skip-not-cancel behavior for an
/// idle/mismatched target can be unit tested without needing to hold the
/// real, host-wide `/run/das-scrub.lock`.
///
/// Each candidate is checked with `scrub::live_scrub_state(mount, fsuuid)`,
/// which verifies via `findmnt` that the mount point is actually backed by
/// that exact filesystem UUID before it will ever report `Running` — an
/// idle/unmounted target's configured mount point is an ordinary directory
/// that falls through to whatever filesystem its parent belongs to, so
/// without that verification this could observe an unrelated live scrub
/// (e.g. a scheduled `btrfs-scrub@` unit on the host root) and mistake it
/// for the DAS target (`bd DAS-Backup-Manager-0kn` review, 2026-08-01). An
/// unverified target simply resolves to `Unknown` and is skipped.
fn find_actively_scrubbing_target(config: &Config) -> Option<(String, String, String)> {
    for label in &config.scrub_target_labels() {
        let Ok(fsuuid) = scrub::resolve_target_fsuuid(config, label) else {
            continue;
        };
        let Some(target) = config.targets.iter().find(|t| t.label == *label) else {
            continue;
        };
        if scrub::live_scrub_state(&target.mount, &fsuuid) == scrub::LiveScrubState::Running {
            return Some((label.clone(), fsuuid, target.mount.clone()));
        }
    }
    None
}

/// Find and cancel the filesystem currently being scrubbed, if any.
///
/// Manual operator action only — never invoked automatically. The scrub
/// lock (`/run/das-scrub.lock`) tells us *whether* a pass is running but not
/// *which* filesystem; once contention on that lock confirms a pass is
/// live, `find_actively_scrubbing_target` locates it (UUID-verified, never
/// by path alone — see its doc comment).
fn cancel_running_scrub(config: &Config) -> Result<String, String> {
    cancel_running_scrub_at(Path::new(scrub::SCRUB_LOCK_PATH), config)
}

/// [`cancel_running_scrub`] with the scrub singleton at `lock`.
fn cancel_running_scrub_at(lock: &Path, config: &Config) -> Result<String, String> {
    match scrub::FileLock::try_acquire(lock) {
        Ok(Some(_lock)) => {
            // Acquired and immediately dropped at end of scope — proof that
            // nothing was scrubbing, not a lock we intend to hold.
            return Ok("No scrub pass is currently running — nothing to cancel.".to_string());
        }
        // Held elsewhere: a pass is running — unless its record names
        // `btrdasd setup`, which holds this lock while it writes the installed
        // files (bd DAS-Backup-Manager-su1b.2).
        Ok(None) => {
            let holder = buttered_dasd::maintenance::holder_of(lock);
            if scrub::holder_is_setup(&holder) {
                return Err(format!(
                    "{} is held by {holder}, not a scrub pass: setup holds it while it writes \
                     the installed files, and there is nothing to cancel. Run `btrdasd scrub \
                     cancel` again once setup has finished, if a pass is then running.",
                    lock.display()
                ));
            }
        }
        Err(e) => return Err(format!("could not check scrub lock: {e}")),
    }

    match find_actively_scrubbing_target(config) {
        Some((label, fsuuid, mount)) => {
            let out = std::process::Command::new("btrfs")
                .args(["scrub", "cancel", &mount])
                .output()
                .map_err(|e| format!("cannot execute 'btrfs scrub cancel': {e}"))?;
            if out.status.success() {
                Ok(format!(
                    "Canceled scrub of '{label}' (uuid={fsuuid}) at {mount}"
                ))
            } else {
                let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
                Err(format!("btrfs scrub cancel {mount} failed: {stderr}"))
            }
        }
        None => Ok(
            "A scrub pass is running (lock held) but no configured target's mount currently \
             shows an active scrub — it may be between filesystems (mounting/unmounting; try \
             again in a few seconds), or it has yielded to a backup and resumes when that \
             backup is done (there is nothing to cancel until then)."
                .to_string(),
        ),
    }
}

/// Who `btrdasd scrub pause` says asked: this process, and the user behind
/// sudo when there is one.
fn pause_requester() -> String {
    let me = format!("btrdasd scrub pause pid {}", std::process::id());
    match std::env::var("SUDO_USER") {
        Ok(u) if !u.is_empty() => format!("{me}, by {u}"),
        _ => me,
    }
}

/// Print `msg` as text or as `{"status":…,"message":…}`.
fn say(json: bool, status: &str, msg: &str) {
    if json {
        println!(
            "{}",
            serde_json::json!({ "status": status, "message": msg })
        );
    } else {
        println!("{msg}");
    }
}

/// `btrdasd scrub pause` (bd DAS-Backup-Manager-su1b.15): the exit status.
fn run_scrub_pause(json: bool) -> i32 {
    let paths = scrub::PausePaths::production();
    let bound = std::time::Duration::from_secs(scrub::PAUSE_ANSWER_SECS);
    if !json {
        println!(
            "Asking the scrub pass to pause (waiting up to {} s for it to end) …",
            bound.as_secs()
        );
    }
    match scrub::pause_pass_at(
        &paths,
        &pause_requester(),
        bound,
        std::time::Duration::from_secs(1),
    ) {
        Ok(scrub::PauseOutcome::NotRunning) => {
            say(
                json,
                "not-running",
                "No scrub pass is running — nothing to pause.",
            );
            0
        }
        Ok(scrub::PauseOutcome::SetupHolds(holder)) => {
            say(
                json,
                "setup",
                &format!(
                    "{} is held by {holder}, not a scrub pass — nothing to pause.",
                    paths.singleton.display()
                ),
            );
            0
        }
        Ok(scrub::PauseOutcome::Paused(labels)) => {
            say(
                json,
                "paused",
                &format!(
                    "Scrub paused: {} — the pass has ended, the unit is not failed. \
                     `btrdasd scrub resume` resumes it; until then a pass that starts does \
                     not run.",
                    labels.join(", ")
                ),
            );
            0
        }
        Ok(scrub::PauseOutcome::EndedUnpaused) => {
            say(
                json,
                "ended",
                "The scrub pass ended before it could pause (it finished): nothing is paused, \
                 and the pause request was taken away.",
            );
            0
        }
        Ok(scrub::PauseOutcome::NoAnswer(holder)) => {
            say(
                json,
                "no-answer",
                &format!(
                    "The scrub pass ({holder}) did not end within {} s. The pause request {} \
                     stays: the pass pauses at its next look. Nothing was killed.",
                    bound.as_secs(),
                    paths.request.display()
                ),
            );
            1
        }
        Err(e) => {
            eprintln!("Error: {e}");
            1
        }
    }
}

/// `btrdasd scrub resume` (bd DAS-Backup-Manager-su1b.15): the exit status.
fn run_scrub_resume(json: bool) -> i32 {
    let paths = scrub::PausePaths::production();
    let start = || {
        let out = std::process::Command::new("systemctl")
            .args(["start", "--no-block", "das-scrub.service"])
            .output()
            .map_err(|e| format!("cannot run systemctl: {e}"))?;
        if out.status.success() {
            Ok(())
        } else {
            Err(format!(
                "systemctl start --no-block das-scrub.service failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ))
        }
    };
    match scrub::resume_pass_at(&paths, &start) {
        Ok(scrub::ResumeOutcome::AlreadyRunning(holder)) => {
            say(
                json,
                "running",
                &format!(
                    "{} is held by {holder}: a pass is already running — nothing changed.",
                    paths.singleton.display()
                ),
            );
            0
        }
        Ok(scrub::ResumeOutcome::Started { removed }) => {
            say(
                json,
                "started",
                &format!(
                    "{}das-scrub.service started: it resumes a filesystem whose scrub was \
                     stopped part-way. `btrdasd scrub status` shows its progress.",
                    if removed { "Pause lifted; " } else { "" }
                ),
            );
            0
        }
        Err(e) => {
            eprintln!("Error: {e}");
            1
        }
    }
}

/// Map a completed (or skipped) scrub pass to `btrdasd scrub run`'s process
/// exit code (`bd DAS-Backup-Manager-18p`).
///
/// This is a CLI-only concern, deliberately kept separate from
/// `ScrubPass::success()` — the engine's own "did everything pass cleanly"
/// bit, unchanged, and still what the FAILURE email and `btrdasd health`
/// Critical escalation key on. The split exists because Sentinel
/// (`cachyos-sentinel`) auto-restarts any systemd unit it observes in
/// `failed` state, and its restart-rate limiter (3 restarts / 600 s) never
/// engages for scrub failures spaced 14–18 h apart (one monthly pass) — so
/// if this exit code mirrored `ScrubPass::success()`, a pass that ran to
/// completion but found real damage on failing hardware would retry-loop
/// the entire multi-hour pass forever. Exit 0 therefore means only "the
/// pass ran" — per-FS outcomes (error counters, aborted scrubs, unmount
/// failures after scrubbing) are irrelevant to this decision and are
/// reported through the email/health channels instead. Exit nonzero means
/// "the pass could not even start" — that fails in seconds, exactly where
/// Sentinel's limiter genuinely brakes a real crash loop.
///
/// - A [`PassStatus::Skipped`] pass (another scrub already running, or
///   `btrdasd setup` still holding the scrub lock after the pass waited for
///   it, said at WARN) is always 0 — no retry would help sooner.
/// - Otherwise: 0 if at least one target's `scrub_launched` is `true` —
///   [`scrub::ScrubFsResult::scrub_launched`] is set only once
///   `resolve_target_fsuuid` and `ensure_mounted` have both succeeded *and*
///   the `btrfs scrub start` child process is confirmed to have launched
///   (`Command::spawn()` returned `Ok`), so this is exactly "a real scrub
///   attempt happened" for that filesystem, regardless of what happened
///   afterward (error counters, aborted, unmount failure post-scrub, or
///   even the scrub process itself later exiting nonzero). Deliberately
///   **not** keyed on `started_epoch != 0`: that field used to be stamped
///   before `spawn()` was even attempted, which meant a spawn failure
///   (binary missing, broken `PATH`) on every target still left every
///   `started_epoch` non-zero and made a fast, systemic setup failure
///   masquerade as "the pass ran" — exactly the inverse of the bug this
///   function exists to prevent (`bd DAS-Backup-Manager-18p` review,
///   2026-08-02). `scrub_launched` is set in the same branch as
///   `started_epoch` now, so the two are always consistent, but this
///   function keys on the explicit flag rather than relying on that
///   consistency.
/// - Otherwise (every target failed before any scrub was ever launched —
///   e.g. all targets unresolvable/unmountable, or the `btrfs` binary
///   itself could not be spawned for any of them): nonzero. This is the
///   one judgment call the brief left explicit: a pass where *some*
///   targets scrubbed and *some* could not be mounted is still 0
///   (scrubbing did occur, and the email/`scrub status` output already
///   surfaces the skips) — only *zero* targets ever reaching a launched
///   scrub counts as "could not run".
///
/// Setup-stage failures before a [`ScrubPass`] value even exists — config
/// load errors, lock-file IO errors, `ScrubError::NoTargets` — never reach
/// this function at all; they already propagate as `Err` through
/// `scrub::run_scrub_pass`'s `?` in the caller and exit nonzero via Rust's
/// default `main()` error handling, which is exactly the desired "could not
/// run" outcome for that class of failure too.
pub fn exit_code_for_pass(pass: &scrub::ScrubPass) -> i32 {
    if pass.status == scrub::PassStatus::Skipped {
        return 0;
    }
    // Paused by hand (bd DAS-Backup-Manager-su1b.15), maybe before any scrub
    // was launched: the unit ends inactive, never failed.
    if pass.status == scrub::PassStatus::Paused || pass.results.iter().any(|r| r.paused.is_some()) {
        return 0;
    }
    let any_scrub_launched = pass.results.iter().any(|r| r.scrub_launched);
    if any_scrub_launched { 0 } else { 1 }
}

/// `btrdasd doctor --json`'s one line, built by serde: a deferral's reason
/// carries the lock holder's record, which may hold any character, so it is
/// never pasted into the text by hand. The keys keep their order, status first.
fn doctor_json(outcome: &doctor::DoctorOutcome) -> Result<String, serde_json::Error> {
    #[derive(serde::Serialize)]
    struct StaleOs<'a> {
        drive: &'a str,
        checked: &'a str,
        age_days: Option<i64>,
        reasons: &'a [String],
    }
    #[derive(serde::Serialize)]
    struct NotChecked<'a> {
        drive: &'a str,
        why: &'a str,
    }
    #[derive(serde::Serialize)]
    #[serde(tag = "status", rename_all = "lowercase")]
    enum Line<'a> {
        Deferred {
            reason: &'a str,
        },
        Ran {
            volumes_checked: usize,
            volumes_failed: usize,
            missing: usize,
            stale: usize,
            undelivered: usize,
            targets_failed: usize,
            targets_absent: usize,
            recovery_os_current: usize,
            recovery_os_stale: Vec<StaleOs<'a>>,
            recovery_os_not_checked: Vec<NotChecked<'a>>,
            scrub_tool_finding: bool,
        },
    }
    serde_json::to_string(&match outcome {
        doctor::DoctorOutcome::Deferred { reason } => Line::Deferred { reason },
        doctor::DoctorOutcome::Ran(dr) => Line::Ran {
            volumes_checked: dr.volumes_checked,
            volumes_failed: dr.volumes_failed.len(),
            missing: dr.missing.len(),
            stale: dr.stale.len(),
            undelivered: dr.undelivered.len(),
            targets_failed: dr.targets_failed.len(),
            targets_absent: dr.targets_absent.len(),
            recovery_os_current: dr.recovery_os_current,
            recovery_os_stale: dr
                .recovery_os_stale
                .iter()
                .map(|o| StaleOs {
                    drive: &o.drive,
                    checked: &o.checked,
                    age_days: o.age_days,
                    reasons: &o.reasons,
                })
                .collect(),
            recovery_os_not_checked: dr
                .recovery_os_not_checked
                .iter()
                .map(|(drive, why)| NotChecked { drive, why })
                .collect(),
            scrub_tool_finding: dr.scrub_tool.is_some(),
        },
    })
}

/// Mail a doctor report through `mailer` ([`report::MAILX`] in production)
/// and say what became of it, as the doctor prints it to stderr.
/// `could_not_run` is the report of a check that could not run.
fn email_doctor_report(
    text: &str,
    cfg: &Config,
    could_not_run: bool,
    mailer: &dyn report::Mailer,
) -> String {
    let (sent, not_sent) = if could_not_run {
        (
            "Doctor failure report emailed",
            "Could not send doctor failure report email",
        )
    } else {
        (
            "Doctor report emailed",
            "Could not send doctor report email",
        )
    };
    match report::send_email_report_with_kind(text, cfg, "Doctor", mailer) {
        Ok(()) => sent.to_string(),
        Err(e) => format!("{not_sent}: {e}"),
    }
}

/// Map a `btrdasd doctor --check-drift` outcome to its process exit code
/// (bd DAS-Backup-Manager-01u, refined by `DAS-Backup-Manager-f6p`). Unlike
/// `exit_code_for_pass`, this command deliberately does NOT collapse "ran but
/// found problems" into 0: a drift check is a fast read-mostly scan with no
/// Sentinel-retry-loop hazard, so exit 1 on drift is useful to scripts and CI
/// and is, as `01u` put it, the whole point of the weekly timer.
///
/// What `01u` did not weigh is that systemd cannot tell a *finding* from a
/// *malfunction*: any nonzero exit put `das-backup-doctor.service` into
/// `failed`, cachyos-sentinel then restarted it and notified `"backup service
/// das-backup-doctor.service last run failed: Result=exit-code"`. The operator
/// was told the checker broke at the exact moment it worked and had something
/// to say, and that alert competed with the drift email carrying the real
/// signal. Measured 2026-08-31: 13:47:34 run → drift found → emailed → exit 1
/// → sentinel restart at 13:47:57 → identical failure → notification 13:48:08.
///
/// The CLI contract is therefore kept and the two meanings that shared exit 1
/// are split, so the unit can succeed on the benign one and fail on the other:
///
/// - `Deferred` (either lock held) is always 0 — nothing went wrong, the
///   check simply yielded to a real backup/scrub or another doctor run.
/// - `Ran` with zero volumes examined is 2 — "could not run" (every
///   configured volume failed to mount or list).
/// - `Ran` with at least one volume that failed to mount/list is **3** — those
///   subvolumes went unexamined. That is an operational fault, not a finding,
///   so the generated unit lets it fail. It outranks drift when both occur:
///   an incomplete check cannot assert that its drift list is complete. A
///   volume the check mounted and could not unmount again is the same kind
///   of operational fault (bd DAS-Backup-Manager-5oc) and is 3 as well, and
///   so is a target the delivery check could not read (bd
///   DAS-Backup-Manager-sp78.7). A pair a readable target holds no recent
///   snapshot of is drift (1).
///   A recovery OS the recorded reading judges stale is drift (1) too; one
///   with no reading to judge is listed and neither (bd
///   DAS-Backup-Manager-xd3).
/// - `Ran` cleanly with drift is **1** — a successful check with a result.
///   `render_systemd_doctor_service` pairs this with `SuccessExitStatus=1`.
/// - Otherwise 0.
///
/// `not_clean()` remains the source of truth for `doctor::format_report` and
/// the `--email` trigger, exactly as `ScrubPass::success()` stayed the source
/// of truth for the scrub FAILURE email while `exit_code_for_pass` narrowed
/// (bd DAS-Backup-Manager-18p). What travels by email is unchanged; only how
/// systemd reads the process is.
///
/// An earlier version checked only `has_drift()`: a run where 1 of 4 volumes
/// failed to mount while the other 3 were clean had `volumes_checked > 0` (so
/// "ran") and `has_drift() == false` — exit 0, while the printed report said
/// `DRIFT DETECTED — FAILURE` and `--email` sent a failure email for the same
/// run. The split below keeps that case nonzero; it moves it from 1 to 3.
pub fn exit_code_for_doctor(outcome: &doctor::DoctorOutcome) -> i32 {
    match outcome {
        doctor::DoctorOutcome::Deferred { .. } => 0,
        doctor::DoctorOutcome::Ran(report) => {
            if !report.ran() {
                2
            } else if report.could_not_examine() {
                3
            } else if report.has_drift() {
                1
            } else {
                0
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Main
// ---------------------------------------------------------------------------

/// What `backup run` asks of the job: incremental unless `--full`, the
/// selection its flags name (none given: not specified), everything after the
/// btrbk steps on, and a report.
fn backup_run_options(
    dry_run: bool,
    full: bool,
    sources: Vec<String>,
    targets: Vec<String>,
) -> BackupOptions {
    BackupOptions {
        mode: if full {
            Some(BackupMode::Full)
        } else {
            Some(BackupMode::Incremental)
        },
        sources: flag_selection(sources),
        targets: flag_selection(targets),
        dry_run,
        boot_archive: true,
        index_after: true,
        email_report: true,
        ..Default::default()
    }
}

/// The status `backup run` exits with, if it is not 0 (see
/// `BackupJobOutcome::exit_code`).
fn backup_run_exit(code: i32) -> Option<i32> {
    (code != 0).then_some(code)
}

/// `backup snapshot` / `send`: the one library step (locks, sources, sync,
/// targets, step, unmount — `backup::run_manual_step`, the order tested there)
/// and what it prints. A step that did its work but left a mount behind prints
/// what it did, then fails.
fn run_manual_step_cli(
    config_path: &Path,
    cfg: &Config,
    job: &str,
    step: &backup::ManualStep,
) -> Result<(), Box<dyn std::error::Error>> {
    let progress = CliProgress;
    let outcome = backup::run_manual_step(
        &backup::SystemBackupHost::new(config_path, job),
        cfg,
        step,
        &progress,
    );
    let say = |done: backup::ManualStepDone| match done {
        backup::ManualStepDone::Snapshots(Some(count)) => println!("Created {count} snapshots"),
        backup::ManualStepDone::Snapshots(None) => {
            println!("Created an unknown number of snapshots (btrbk's log did not say)");
        }
        backup::ManualStepDone::Static => println!("Static subvolumes: done (see the log above)"),
        backup::ManualStepDone::Sent { snapshots, bytes } => {
            println!(
                "Sent {snapshots} snapshots ({})",
                report::format_bytes(bytes)
            );
        }
    };
    match outcome {
        backup::ManualStepOutcome::Declined => {
            println!("{}", backup::declined_line());
            Ok(())
        }
        backup::ManualStepOutcome::Done(done) => {
            say(done);
            Ok(())
        }
        backup::ManualStepOutcome::Failed { done, why } => {
            if let Some(done) = done {
                say(done);
            }
            Err(why.into())
        }
    }
}

/// A `--sources` / `--targets` flag as the selection the run is given: no flag
/// is "not specified" (all); a flag that names something is exactly that. A
/// flag that names nothing real (`--targets ''`) arrives as a list holding an
/// empty label and is refused as an unknown one — it never reads as "all".
fn flag_selection(list: Vec<String>) -> Option<Vec<String>> {
    (!list.is_empty()).then_some(list)
}

/// `backup run --json`: the counts and size are `null` when the run could not
/// take them, never 0 (bd DAS-Backup-Manager-no4, -3lpr).
fn backup_run_json(result: &backup::BackupResult) -> String {
    let count = |n: Option<usize>| serde_json::Value::from(n).to_string();
    format!(
        "{{\"success\":{},\"snapshots_created\":{},\"snapshots_sent\":{},\"bytes_sent\":{},\"duration_secs\":{}}}",
        result.success,
        count(result.snapshots_created),
        count(result.snapshots_sent),
        serde_json::Value::from(result.bytes_sent),
        result.duration_secs
    )
}

/// What `backup run` prints on stdout without `--json`: [`backup_run_line`],
/// then whether the recovery OSes were recorded, when the run read any
/// (bd DAS-Backup-Manager-58c8).
fn backup_run_text(result: &backup::BackupResult) -> String {
    let mut text = format!("{}\n", backup_run_line(result));
    let recovery_os = result.recovery_os.message_line();
    if !recovery_os.is_empty() {
        text.push_str(&recovery_os);
        text.push('\n');
    }
    text
}

/// `backup run`'s one-line outcome. A count the run could not take reads
/// `unknown`, never 0.
fn backup_run_line(result: &backup::BackupResult) -> String {
    let count = |n: Option<usize>| report::format_count(n.map(|n| n as u64));
    format!(
        "Backup {}: snapshots created: {}, sent: {}, {} in {}s",
        if result.success {
            "succeeded"
        } else {
            "FAILED"
        },
        count(result.snapshots_created),
        count(result.snapshots_sent),
        report::format_size(result.bytes_sent),
        result.duration_secs
    )
}

/// `subvol expire`'s exit status when only the time since the last recorded run
/// held it back: `backup-run.sh` records exactly this one as WARN, every other
/// nonzero status as FAIL (bd DAS-Backup-Manager-su1b.37).
const EXPIRE_HELD_BY_CLOCK_GAP: i32 = 4;

/// Whether `subvol expire` failed overall: the expiry itself did, or snapshots
/// are gone and the index still lists them. The database is not opened at all
/// when nothing was deleted (it may not exist yet). A deleted primary-target
/// snapshot with no index row at its path is printed on stdout, after the
/// report section it belongs to, and is not a failure (bd
/// DAS-Backup-Manager-12k).
fn expire_failed(
    outcome_failed: bool,
    deleted: &[PathBuf],
    indexed: &[PathBuf],
    db: &Path,
) -> bool {
    let mut failed = outcome_failed;
    if deleted.is_empty() {
        return failed;
    }
    match buttered_dasd::expire::prune_deleted_from_index(db, deleted, indexed) {
        Ok(Some(shortfall)) => print!("{shortfall}"),
        Ok(None) => {}
        Err(e) => {
            eprintln!("Warning: deleted snapshots could not be removed from the index: {e}");
            failed = true;
        }
    }
    failed
}

/// `recovery-os hold-disk` prints one plain line for a script to read and has
/// no JSON form, so the global `--json` is refused rather than ignored.
fn hold_disk_json_refusal(json: bool) -> Option<&'static str> {
    json.then_some(
        "recovery-os hold-disk has no JSON output; it prints one line, `held <path> pid <pid>`",
    )
}

/// `btrdasd recovery-os`: prints the section (or JSON) and returns the exit
/// code — 0 current, 1 stale, 2 could not be checked. `hold-disk`: 0 released
/// by a signal, 2 refused.
fn run_recovery_os(action: RecoveryOsAction, json: bool) -> i32 {
    use buttered_dasd::recovery_os as ros;
    let load = |config: &Path| {
        Config::load(config).map_err(|e| {
            eprintln!("Error: cannot read {}: {e}", config.display());
        })
    };
    let today = buttered_dasd::caldate::local_today();
    match action {
        RecoveryOsAction::HoldDisk { device } => {
            if let Some(why) = hold_disk_json_refusal(json) {
                eprintln!("Error: {why}");
                return 2;
            }
            ros::hold_disk::run(&device)
        }
        RecoveryOsAction::ClearDrive {
            label,
            report_only,
            config,
        } => {
            if json {
                println!("CLEAR DRIVE: CANNOT-RUN  (clear-drive has no JSON output)");
                return 2;
            }
            cmd_clear_drive(&label, &config, report_only)
        }
        RecoveryOsAction::Inspect {
            root,
            label,
            config,
        } => {
            let Ok(cfg) = load(&config) else { return 2 };
            let host = ros::host_versions();
            let max = cfg.recovery_os.max_age_days;
            let mut entry = ros::inspect_drive(&label, &root, &host, &today, max);
            ros::warn_of_older_package(&cfg, &mut entry);
            if json {
                println!("{}", ros::entry_json(&entry));
            } else {
                print!(
                    "{}",
                    ros::format_section(std::slice::from_ref(&entry), &host)
                );
            }
            ros::exit_code(std::slice::from_ref(&entry))
        }
        RecoveryOsAction::Status {
            config,
            state_file,
            report_only,
        } => {
            let Ok(cfg) = load(&config) else { return 2 };
            let host = ros::host_versions();
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs() as i64);
            // One stderr line before and after each drive: backup-run.sh
            // logs them, and after its bound fires the last one names the
            // drive that was being read (bd kbzr).
            let run = ros::status_run_noting(
                &cfg,
                state_file.as_deref(),
                &host,
                &today,
                now,
                &health::is_mountpoint,
                &ros::mounted_uuid,
                &ros::drive_partition_ids,
                &move |t, ids| ros::check_esp_with(t, ids, report_only),
                &mut |n| eprintln!("recovery-os: {n}"),
            );
            if json {
                let all: Vec<_> = run.entries.iter().map(ros::entry_json).collect();
                println!("{}", serde_json::Value::from(all));
            } else {
                print!("{}", ros::format_section(&run.entries, &host));
            }
            if let Some(e) = &run.state_error {
                let e = buttered_dasd::holders::safe(e);
                eprintln!("Error: could not record the result: {e}");
            }
            run.code
        }
        RecoveryOsAction::Record { config, labels } => {
            let Ok(cfg) = load(&config) else { return 1 };
            let outcome = backup::record_recovery_os_job(
                &backup::SystemRecordHost {
                    job: "btrdasd recovery-os record".into(),
                },
                &cfg,
                &labels,
                &CliProgress,
            );
            let (out, err) = record_outcome_text(&outcome, json);
            print!("{out}");
            eprint!("{err}");
            outcome.exit_code()
        }
    }
}

/// What `recovery-os record` prints, as (stdout, stderr): the section (or
/// JSON) and its verdict on stdout; a refusal, a deferral, or a mount left
/// behind on stderr.
fn record_outcome_text(outcome: &backup::RecordOutcome, json: bool) -> (String, String) {
    use buttered_dasd::recovery_os as ros;
    match outcome {
        backup::RecordOutcome::CouldNotStart(why) | backup::RecordOutcome::Aborted(why) => {
            (String::new(), format!("Error: {why}\n"))
        }
        backup::RecordOutcome::Deferred(why) => (
            String::new(),
            format!(
                "Deferred — {why}; nothing was mounted (exit {})\n",
                buttered_dasd::maintenance::DEFERRED_EXIT_CODE
            ),
        ),
        backup::RecordOutcome::Ran {
            recording,
            not_mounted,
            still_mounted,
        } => {
            let out = if json {
                let drives: Vec<_> = recording.entries.iter().map(ros::entry_json).collect();
                let doc = serde_json::json!({
                    "status": recording.status.word(),
                    "detail": recording.detail,
                    "drives": drives,
                    "not_mounted": not_mounted,
                    "still_mounted": still_mounted,
                });
                format!("{doc}\n")
            } else {
                format!(
                    "{}Recovery OS: {}  ({})\n",
                    recording.section,
                    recording.status.word(),
                    recording.detail
                )
            };
            let err = mount::still_mounted_error(still_mounted)
                .map(|e| format!("Error: {e}\n"))
                .unwrap_or_default();
            (out, err)
        }
    }
}

// ---------------------------------------------------------------------------
// walk and restore: the interactive commands that mount the targets
// ---------------------------------------------------------------------------

/// Where `walk` and the `restore` commands find the DAS maintenance lock, and
/// the hold their caller may have handed down ([`maintenance::DELEGATED_FD_ENV`]).
struct CliLock {
    site: maintenance::LockSite,
    delegated: Option<std::ffi::OsString>,
}

impl CliLock {
    fn production() -> Self {
        Self {
            site: maintenance::LockSite::production(),
            delegated: std::env::var_os(maintenance::DELEGATED_FD_ENV),
        }
    }
}

/// What `walk` and the `restore` commands are run with.
struct Interactive<'a> {
    json: bool,
    /// Defer instead of waiting for the maintenance lock.
    no_wait: bool,
    lock: &'a CliLock,
    progress: &'a dyn ProgressCallback,
}

/// How `walk`, `forget`, `purge` or a `restore` command ended, when it could
/// start.
#[derive(Debug, PartialEq, Eq)]
enum Ran {
    Done,
    /// The lock was held (`walk` and `restore`: with `--no-wait`): nothing
    /// was mounted.
    Deferred,
    /// A restore began and some member or step failed (bd hlj4), or a
    /// `forget`/`purge` left a copy behind (bd eg4j.27); what went wrong was
    /// printed.
    Failed,
}

/// The exit code that is not 0: [`maintenance::DEFERRED_EXIT_CODE`] after a
/// deferral, 3 after a run that began and failed — the house rule
/// (0 clean, 3 began and something failed, 1 could not start).
fn ran_exit_code(ran: &Ran) -> Option<i32> {
    match ran {
        Ran::Done => None,
        Ran::Deferred => Some(maintenance::DEFERRED_EXIT_CODE),
        Ran::Failed => Some(backup::BootStep::mount_failure_exit_code()),
    }
}

/// A restore that reported any error failed, however much it restored.
fn restored_outcome(result: &restore::RestoreResult) -> Ran {
    if result.errors.is_empty() {
        Ran::Done
    } else {
        Ran::Failed
    }
}

/// The DAS maintenance lock for `walk` or a `restore` command, before it
/// mounts anything (bd DAS-Backup-Manager-frb): the hold its caller handed
/// down, if one is named; otherwise taken — waiting for it, after saying who
/// holds it, unless `--no-wait`. `None` means deferred: the line is printed,
/// and the command exits [`maintenance::DEFERRED_EXIT_CODE`]. A lock held by
/// the command's own caller that did not hand it down is an error at once:
/// waiting for it would never end.
fn hold_for_cli(
    job: &str,
    run: &Interactive<'_>,
) -> Result<Option<maintenance::MaintenanceHeld>, Box<dyn std::error::Error>> {
    let site = &run.lock.site;
    if let Some(raw) = &run.lock.delegated {
        let fd = raw
            .to_str()
            .and_then(|s| s.trim().parse::<std::os::fd::RawFd>().ok())
            .ok_or_else(|| {
                format!(
                    "{}={raw:?} is not a descriptor number",
                    maintenance::DELEGATED_FD_ENV
                )
            })?;
        return Ok(Some(maintenance::MaintenanceHeld::delegated_at(
            &site.path, fd,
        )?));
    }
    let never = || false;
    let callers = maintenance::Callers::of_this_process();
    match maintenance::wait_for(site, job, run.no_wait, Some(&callers), &never, run.progress)? {
        maintenance::Waited::Held(held) => Ok(Some(held)),
        maintenance::Waited::CallerHolds { pid, record } => {
            Err(maintenance::caller_holds_line(pid, &record).into())
        }
        maintenance::Waited::Deferred { holder } | maintenance::Waited::Cancelled { holder } => {
            if run.json {
                println!(
                    "{}",
                    serde_json::json!({ "deferred": true, "holder": holder })
                );
            } else {
                println!("{}", maintenance::deferred_line(&site.path, &holder));
            }
            Ok(None)
        }
    }
}

/// `btrdasd backup mount-target`: the guarded mount of one RAID-1 target,
/// for `backup-run.sh` (write intent) and `backup-verify.sh` (`--read-only`,
/// bd DAS-Backup-Manager-su1b.23). Only under a handed-down maintenance lock, at a mount
/// point that exists and is not mounted (the script's own leftover check ran
/// first). The mount is left for the script, which unmounts it.
fn cmd_mount_target(label: &str, config: &Path, read_only: bool) -> i32 {
    let lock = CliLock::production();
    let (line, code) =
        mount_target_outcome(label, config, read_only, &lock, &|cfg, target, held| {
            mount::mount_guarded_target(
                cfg,
                target,
                buttered_dasd::raid_guard::Job::for_mount_target(read_only).intent(),
                &CliProgress,
                held,
            )
        });
    println!("{line}");
    code
}

/// The guarded mount `mount-target` asks for: the configuration to mount
/// with, the target and the proof of the maintenance lock (the job's intent
/// is the caller's: `raid_guard::Job::for_mount_target`).
type GuardedMounter<'a> = dyn Fn(
        &Config,
        &buttered_dasd::config::Target,
        &maintenance::MaintenanceHeld,
    ) -> Result<buttered_dasd::raid_guard::Outcome, buttered_dasd::raid_guard::Failure>
    + 'a;

/// What `mount-target` prints and exits with, the mount itself handed in as
/// `mounter`: exit 2 and a `CANNOT-RUN` line when it could not start (a
/// configuration, label, lock or mount point that is wrong), else the guard's
/// own line and exit code (`raid_guard::cli_line`).
fn mount_target_outcome(
    label: &str,
    config: &Path,
    read_only: bool,
    lock: &CliLock,
    mounter: &GuardedMounter<'_>,
) -> (String, i32) {
    let cannot_run = |why: String| (format!("RAID GUARD: CANNOT-RUN  ({why})"), 2);
    let cfg = match Config::load(config) {
        Ok(c) => c,
        Err(e) => return cannot_run(format!("cannot read {}: {e}", config.display())),
    };
    let Some(target) = cfg.targets.iter().find(|t| t.label == label) else {
        return cannot_run(format!("no [[target]] labelled '{label}'"));
    };
    if !buttered_dasd::raid_guard::is_guarded(target) {
        return cannot_run(format!(
            "target '{label}' is not a RAID-1 target (mount_uuid and two or more serials)"
        ));
    }
    let Some(raw) = &lock.delegated else {
        return cannot_run(format!(
            "only under a maintenance lock handed down by {}",
            maintenance::DELEGATED_FD_ENV
        ));
    };
    let held = match raw
        .to_str()
        .and_then(|s| s.trim().parse::<std::os::fd::RawFd>().ok())
        .ok_or_else(|| {
            format!(
                "{}={raw:?} is not a descriptor number",
                maintenance::DELEGATED_FD_ENV
            )
        })
        .and_then(|fd| maintenance::MaintenanceHeld::delegated_at(&lock.site.path, fd))
    {
        Ok(h) => h,
        Err(e) => return cannot_run(e),
    };
    let mount_path = Path::new(&target.mount);
    if !mount_path.is_dir() {
        return cannot_run(format!("{} is not a directory", target.mount));
    }
    if health::is_mountpoint(mount_path) {
        return cannot_run(format!("{} is already a mount point", target.mount));
    }
    // --read-only is a read-only mount, whatever [das].mount_opts says: the
    // caller (backup-verify.sh) is a diagnostic, and the guard writes nothing
    // (no record, no witness) under `ro` (bd DAS-Backup-Manager-su1b.30).
    let mut mount_cfg = cfg.clone();
    mount_cfg.das.mount_opts = mount_target_opts(&cfg.das.mount_opts, read_only);
    let result = mounter(&mount_cfg, target, &held);
    buttered_dasd::raid_guard::cli_line(&result)
}

/// `btrdasd backup clear-target` (bd DAS-Backup-Manager-su1b.12): only
/// under a maintenance lock handed down, as `mount-target`. Without
/// `--leftover` the target must have a `mount_uuid` (RAID-1 or a single
/// drive, bd eg4j.19); a leftover may be any.
fn cmd_clear_target(label: &str, config: &Path, leftover: bool, report_only: bool) -> i32 {
    let lock = CliLock::production();
    let (line, code) = clear_target_outcome(label, config, leftover, &lock, &|target, held| {
        mount::clear_target(target, leftover, report_only, &CliProgress, held)
    });
    println!("{line}");
    code
}

/// The clearing `clear-target` asks for: the target and the proof of the
/// maintenance lock.
type TargetClearer<'a> = dyn Fn(&buttered_dasd::config::Target, &maintenance::MaintenanceHeld) -> mount::ClearTarget
    + 'a;

/// What `clear-target` prints and exits with, the clearing itself handed in
/// as `clearer`: exit 2 and a `CANNOT-RUN` line when it could not start (a
/// configuration, label, target kind or lock that is wrong), else the
/// clearing's own line and exit code (0 cleared, 3 refused, 2 could not run).
fn clear_target_outcome(
    label: &str,
    config: &Path,
    leftover: bool,
    lock: &CliLock,
    clearer: &TargetClearer<'_>,
) -> (String, i32) {
    let cannot_run = |why: String| mount::ClearTarget::CannotRun(why).line();
    let cfg = match Config::load(config) {
        Ok(c) => c,
        Err(e) => return cannot_run(format!("cannot read {}: {e}", config.display())),
    };
    let Some(target) = cfg.targets.iter().find(|t| t.label == label) else {
        return cannot_run(format!("no [[target]] labelled '{label}'"));
    };
    if !leftover && target.mount_uuid.as_deref().is_none_or(str::is_empty) {
        return cannot_run(format!(
            "target '{label}' has no mount_uuid: there is no filesystem to look for"
        ));
    }
    let held = match handed_down_hold(lock) {
        Ok(h) => h,
        Err(e) => return cannot_run(e),
    };
    clearer(target, &held).line()
}

/// The maintenance lock a caller handed down (`DAS_MAINTENANCE_LOCK_FD`),
/// proved; `Err` says why there is none.
fn handed_down_hold(lock: &CliLock) -> Result<maintenance::MaintenanceHeld, String> {
    let Some(raw) = &lock.delegated else {
        return Err(format!(
            "only under a maintenance lock handed down by {}",
            maintenance::DELEGATED_FD_ENV
        ));
    };
    raw.to_str()
        .and_then(|s| s.trim().parse::<std::os::fd::RawFd>().ok())
        .ok_or_else(|| {
            format!(
                "{}={raw:?} is not a descriptor number",
                maintenance::DELEGATED_FD_ENV
            )
        })
        .and_then(|fd| maintenance::MaintenanceHeld::delegated_at(&lock.site.path, fd))
}

/// `btrdasd recovery-os clear-drive` (bd DAS-Backup-Manager-eg4j.19): only
/// under a maintenance lock handed down, as `clear-target`.
fn cmd_clear_drive(label: &str, config: &Path, report_only: bool) -> i32 {
    let lock = CliLock::production();
    let (line, code) = clear_drive_outcome(label, config, &lock, &|target, held| {
        mount::clear_drive(target, report_only, &CliProgress, held)
    });
    println!("{line}");
    code
}

/// The drive clearing `clear-drive` asks for.
type DriveClearer<'a> =
    dyn Fn(&buttered_dasd::config::Target, &maintenance::MaintenanceHeld) -> mount::ClearDrive + 'a;

/// What `clear-drive` prints and exits with: exit 2 and a `CANNOT-RUN` line
/// when the configuration, label or lock is wrong, else the clearing's own
/// line and exit code (0 cleared, 3 refused, 2 could not run).
fn clear_drive_outcome(
    label: &str,
    config: &Path,
    lock: &CliLock,
    clearer: &DriveClearer<'_>,
) -> (String, i32) {
    let cannot_run = |why: String| mount::ClearDrive::CannotRun(why).line();
    let cfg = match Config::load(config) {
        Ok(c) => c,
        Err(e) => return cannot_run(format!("cannot read {}: {e}", config.display())),
    };
    let Some(target) = cfg.targets.iter().find(|t| t.label == label) else {
        return cannot_run(format!("no [[target]] labelled '{label}'"));
    };
    match handed_down_hold(lock) {
        Ok(held) => clearer(target, &held).line(),
        Err(e) => cannot_run(e),
    }
}

/// The mount options `btrdasd backup mount-target` passes the guard: the
/// configured ones, or for `--read-only` those without `rw`/`ro` and then `ro`
/// (bd DAS-Backup-Manager-su1b.30).
fn mount_target_opts(opts: &str, read_only: bool) -> String {
    if !read_only {
        return opts.to_string();
    }
    let mut kept: Vec<&str> = opts
        .split(',')
        .map(str::trim)
        .filter(|o| !o.is_empty() && *o != "rw" && *o != "ro")
        .collect();
    kept.push("ro");
    kept.join(",")
}

/// `btrdasd backup raid-check`: the end-of-job check of one RAID-1 target
/// `backup-run.sh` mounted, before it unmounts it (bd
/// DAS-Backup-Manager-su1b.14). Only under a handed-down maintenance lock,
/// with the target mounted at its path.
fn cmd_raid_check(label: &str, config: &Path) -> i32 {
    let cannot_run = |why: String| {
        println!("RAID CHECK: CANNOT-RUN  ({why})");
        2
    };
    let cfg = match Config::load(config) {
        Ok(c) => c,
        Err(e) => return cannot_run(format!("cannot read {}: {e}", config.display())),
    };
    let Some(target) = cfg.targets.iter().find(|t| t.label == label) else {
        return cannot_run(format!("no [[target]] labelled '{label}'"));
    };
    if !buttered_dasd::raid_guard::is_guarded(target) {
        return cannot_run(format!(
            "target '{label}' is not a RAID-1 target (mount_uuid and two or more serials)"
        ));
    }
    let lock = CliLock::production();
    let Some(raw) = &lock.delegated else {
        return cannot_run(format!(
            "only under a maintenance lock handed down by {}",
            maintenance::DELEGATED_FD_ENV
        ));
    };
    if let Err(e) = raw
        .to_str()
        .and_then(|s| s.trim().parse::<std::os::fd::RawFd>().ok())
        .ok_or_else(|| {
            format!(
                "{}={raw:?} is not a descriptor number",
                maintenance::DELEGATED_FD_ENV
            )
        })
        .and_then(|fd| maintenance::MaintenanceHeld::delegated_at(&lock.site.path, fd))
    {
        return cannot_run(e);
    }
    if !health::is_mountpoint(Path::new(&target.mount)) {
        return cannot_run(format!("{} is not mounted", target.mount));
    }
    let check = mount::raid_end_check(&cfg, target);
    println!("{}", buttered_dasd::raid_guard::end_check_line(&check));
    0
}

/// `btrdasd raid accept <label>` (bd DAS-Backup-Manager-su1b.11): root only,
/// under the backup singleton and the maintenance lock, both taken without
/// waiting (held: exit 75). The label (and, with every member present and
/// differing generations, the serial of the member to keep, bd su1b.21) is
/// read from a terminal; anything else accepts nothing.
fn cmd_raid_accept(label: &str, config: &Path, db: &Path) -> i32 {
    use std::io::IsTerminal;
    // SAFETY: geteuid(2) takes nothing and cannot fail.
    if unsafe { libc::geteuid() } != 0 {
        eprintln!("Error: btrdasd raid accept must be run as root");
        return 1;
    }
    let cfg = match Config::load(config) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("Error: cannot read {}: {e}", config.display());
            return 1;
        }
    };
    let job = "btrdasd raid accept";
    let singleton_path = buttered_dasd::backup::config_edit_lock_path();
    let singleton = match buttered_dasd::backup::SingletonHeld::try_acquire_at(&singleton_path, job)
    {
        Ok(Some(held)) => held,
        Ok(None) => {
            eprintln!(
                "Not accepted, nothing changed: {} holds {}. Try again when it finishes.",
                maintenance::holder_of(&singleton_path),
                singleton_path.display()
            );
            return 75;
        }
        Err(e) => {
            eprintln!("Error: {e}");
            return 1;
        }
    };
    let maintenance_path = Path::new(scrub::MAINTENANCE_LOCK_PATH);
    let held = match maintenance::MaintenanceHeld::try_acquire_at(maintenance_path, job) {
        Ok(Some(held)) => held,
        Ok(None) => {
            eprintln!(
                "Not accepted, nothing changed: {} holds {}. Try again when it finishes.",
                maintenance::holder_of(maintenance_path),
                maintenance_path.display()
            );
            return 75;
        }
        Err(e) => {
            eprintln!("Error: {e}");
            return 1;
        }
    };
    // The terminal: shows `text` (when any), asks `prompt`, returns the line
    // typed. Never a `--yes`, never a non-terminal answer.
    let terminal = |text: &str, prompt: &str| -> Result<String, String> {
        terminal_answer(
            text,
            prompt,
            std::io::stdin().is_terminal(),
            &mut std::io::stdin().lock(),
            &mut std::io::stdout(),
        )
    };
    let mut confirm = |explanation: &str| {
        terminal(
            explanation,
            &format!("To accept, type the target label exactly ({label}): "),
        )
    };
    let mut ask = |text: &str, prompt: &str| terminal(text, prompt);
    let result = mount::raid_accept(
        &cfg,
        label,
        db,
        buttered_dasd::raid_guard::Terminal {
            confirm: &mut confirm,
            ask: Some(&mut ask),
        },
        &CliProgress,
        &singleton,
        &held,
    );
    let (code, out, err) = raid_accept_outcome(label, &result);
    print_raid_accept(&out, &err, &mut std::io::stdout(), &mut std::io::stderr());
    code
}

/// The `raid accept` outcome as it is shown: each stderr line, then the
/// stdout text when there is any.
fn print_raid_accept(
    out: &str,
    err: &[String],
    stdout: &mut dyn std::io::Write,
    stderr: &mut dyn std::io::Write,
) {
    for line in err {
        writeln!(stderr, "{line}").expect("writing to stderr");
    }
    if !out.is_empty() {
        writeln!(stdout, "{out}").expect("writing to stdout");
    }
}

/// Shows `text` (when any) and asks `prompt` on `out`, reads one line from
/// `input`. `Err` when `is_terminal` is false: an answer is never taken
/// from a pipe (there is no `--yes`).
fn terminal_answer(
    text: &str,
    prompt: &str,
    is_terminal: bool,
    input: &mut dyn std::io::BufRead,
    out: &mut dyn std::io::Write,
) -> Result<String, String> {
    if !text.is_empty() {
        writeln!(out, "{text}").map_err(|e| e.to_string())?;
    }
    if !is_terminal {
        return Err(
            "standard input is not a terminal: run it at a terminal and type the answers (there is no --yes)"
                .into(),
        );
    }
    write!(out, "{prompt}").map_err(|e| e.to_string())?;
    out.flush().map_err(|e| e.to_string())?;
    let mut line = String::new();
    input
        .read_line(&mut line)
        .map_err(|e| format!("cannot read the answer: {e}"))?;
    Ok(line)
}

/// What `btrdasd raid accept` prints and exits with once the accept ran:
/// (exit code, stdout, stderr lines). 0 with the `Accepted:` line (and each
/// warning on stderr); 1 with `Error: <why>`.
fn raid_accept_outcome(
    label: &str,
    result: &Result<mount::RaidAccepted, String>,
) -> (i32, String, Vec<String>) {
    match result {
        Ok(done) => {
            let list = |ms: &[buttered_dasd::raid_guard::PeriodMember]| {
                ms.iter()
                    .map(|m| format!("devid {} {}", m.devid, m.dev_uuid))
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            (
                0,
                format!(
                    "Accepted: target '{label}' now runs on {}; {} refused until wiped or removed from the filesystem.",
                    list(&done.accepted.after.members),
                    list(&done.accepted.after.rejected)
                ),
                done.warnings
                    .iter()
                    .map(|w| format!("WARNING: {w}"))
                    .collect(),
            )
        }
        Err(why) => (1, String::new(), vec![format!("Error: {why}")]),
    }
}

/// `btrdasd walk`.
fn cmd_walk(
    target: &Path,
    db: &str,
    config: &Path,
    run: &Interactive<'_>,
) -> Result<Ran, Box<dyn std::error::Error>> {
    let (json, progress) = (run.json, run.progress);
    let cfg = Config::load(config)?;
    let Some(held) = hold_for_cli("btrdasd walk", run)? else {
        return Ok(Ran::Deferred);
    };
    let mut guard =
        mount::ensure_targets_mounted(&cfg, buttered_dasd::raid_guard::Job::Walk, progress, &held)?;
    let database = Database::open(db)?;
    // A mount point is not an identity: the root must be the configured
    // filesystem's top level before anything is read from or pruned under it.
    let verified = checked_roots(&cfg);
    let result = match verified.refusal_for(target) {
        Some(_) => None,
        None => Some(indexer::walk(target, &database)),
    };
    // Reconcile while the targets are still mounted — the prune is only
    // ever safe under a verified top-level mount (bd DAS-Backup-Manager-cu8).
    let reconciled = run_reconcile(&database, &cfg, &verified, false);
    let still_mounted = guard.unmount(progress);
    let Some(result) = result else {
        mount::require_released(&still_mounted)?;
        // checked_roots has printed why; say once what it meant (bd 71q1, F4).
        return Err(format!(
            "{} was not walked: refused, as said above",
            target.display()
        )
        .into());
    };
    let result = result?;
    let (out, warning) = walk_report(json, &result, &reconciled);
    print!("{out}");
    if let Some(warning) = warning {
        eprintln!("{warning}");
    }
    mount::require_released(&still_mounted)?;
    Ok(Ran::Done)
}

/// What `walk` prints on stdout, and the warning for stderr when the
/// reconcile failed (text output only, as before).
fn walk_report(
    json: bool,
    result: &indexer::WalkResult,
    reconciled: &rusqlite::Result<reconcile::PruneStats>,
) -> (String, Option<String>) {
    if json {
        let out = format!(
            "{{\"discovered\":{},\"indexed\":{},\"skipped\":{}}}\n",
            result.snapshots_discovered, result.snapshots_indexed, result.snapshots_skipped
        );
        return (out, None);
    }
    let mut out = format!(
        "Discovered: {} snapshots\nIndexed:    {} new\nSkipped:    {} already indexed\n",
        result.snapshots_discovered, result.snapshots_indexed, result.snapshots_skipped
    );
    let mut warning = None;
    match reconciled {
        Ok(stats) if stats.snapshots_removed > 0 => out.push_str(&format!(
            "Reconciled: {} stale snapshots pruned ({} spans repaired, {} removed, {} files dropped)\n",
            stats.snapshots_removed, stats.spans_repaired, stats.spans_removed, stats.files_removed
        )),
        Ok(stats) if stats.snapshots_renamed > 0 => {}
        Ok(_) => out.push_str("Reconciled: index already consistent\n"),
        Err(e) => warning = Some(format!("Warning: reconcile failed: {e}")),
    }
    if let Ok(stats) = reconciled
        && stats.snapshots_renamed > 0
    {
        out.push_str(&format!(
            "Reconciled: {} snapshots gone from the source now listed at their copy on a target\n",
            stats.snapshots_renamed
        ));
    }
    for r in &result.results {
        out.push_str(&format!(
            "  {} files ({} new, {} extended, {} changed, {} errors)\n",
            r.files_total, r.files_new, r.files_extended, r.files_changed, r.scan_errors
        ));
    }
    (out, warning)
}

/// What `restore file` and `restore snapshot` print on stdout, and the error
/// lines for stderr (text output only, as before).
fn restored_report(json: bool, result: &restore::RestoreResult) -> (String, Vec<String>) {
    if json {
        // `files_restored` is null when the restore counted no files (a
        // btrfs send/receive restores a whole subvolume); never 0 for that.
        let files = result
            .files_restored
            .map_or_else(|| "null".to_string(), |n| n.to_string());
        let out = format!(
            "{{\"files_restored\":{},\"bytes_restored\":{},\"errors\":{},\"duration_secs\":{}}}\n",
            files,
            result.bytes_restored,
            result.errors.len(),
            result.duration_secs
        );
        return (out, Vec::new());
    }
    let what = result.files_restored.map_or_else(
        || "whole snapshot (file count not taken)".to_string(),
        |n| format!("{n} files"),
    );
    let out = format!(
        "Restored {} ({}) in {}s\n",
        what,
        report::format_bytes(result.bytes_restored),
        result.duration_secs
    );
    let errors = result
        .errors
        .iter()
        .map(|e| format!("  ERROR: {e}"))
        .collect();
    (out, errors)
}

/// `btrdasd restore file`.
fn cmd_restore_file(
    snapshot: &Path,
    dest: &Path,
    files: &[String],
    config: &Path,
    run: &Interactive<'_>,
) -> Result<Ran, Box<dyn std::error::Error>> {
    let (json, progress) = (run.json, run.progress);
    let cfg = Config::load(config)?;
    let Some(held) = hold_for_cli("btrdasd restore file", run)? else {
        return Ok(Ran::Deferred);
    };
    let mut guard = mount::ensure_targets_mounted(
        &cfg,
        buttered_dasd::raid_guard::Job::RestoreFiles,
        progress,
        &held,
    )?;
    let file_refs: Vec<&str> = files.iter().map(|s| s.as_str()).collect();
    let result = restore::restore_files(
        snapshot,
        &file_refs,
        dest,
        &cfg.restore.allowed_roots,
        &restore::snapshot_source_roots(&cfg),
        progress,
    );
    let still_mounted = guard.unmount(progress);
    let result = result?;
    let (out, errors) = restored_report(json, &result);
    print!("{out}");
    for line in errors {
        eprintln!("{line}");
    }
    mount::require_released(&still_mounted)?;
    Ok(restored_outcome(&result))
}

/// `btrdasd restore snapshot`.
fn cmd_restore_snapshot(
    snapshot: &Path,
    dest: &Path,
    config: &Path,
    run: &Interactive<'_>,
) -> Result<Ran, Box<dyn std::error::Error>> {
    let (json, progress) = (run.json, run.progress);
    let cfg = Config::load(config)?;
    let Some(held) = hold_for_cli("btrdasd restore snapshot", run)? else {
        return Ok(Ran::Deferred);
    };
    let mut guard = mount::ensure_targets_mounted(
        &cfg,
        buttered_dasd::raid_guard::Job::RestoreSnapshot,
        progress,
        &held,
    )?;
    let result = restore::restore_snapshot(
        snapshot,
        dest,
        &cfg.restore.allowed_roots,
        &restore::snapshot_source_roots(&cfg),
        progress,
    );
    let still_mounted = guard.unmount(progress);
    let result = result?;
    let (out, errors) = restored_report(json, &result);
    print!("{out}");
    for line in errors {
        eprintln!("{line}");
    }
    mount::require_released(&still_mounted)?;
    Ok(restored_outcome(&result))
}

/// `btrdasd restore browse`.
fn cmd_restore_browse(
    snapshot: &Path,
    prefix: Option<&str>,
    config: &Path,
    run: &Interactive<'_>,
) -> Result<Ran, Box<dyn std::error::Error>> {
    let (json, progress) = (run.json, run.progress);
    let cfg = Config::load(config)?;
    let Some(held) = hold_for_cli("btrdasd restore browse", run)? else {
        return Ok(Ran::Deferred);
    };
    let mut guard = mount::ensure_targets_mounted(
        &cfg,
        buttered_dasd::raid_guard::Job::Browse,
        progress,
        &held,
    )?;
    let entries = restore::browse_snapshot(snapshot, prefix);
    let still_mounted = guard.unmount(progress);
    print!("{}", browse_listing(json, &entries?));
    mount::require_released(&still_mounted)?;
    Ok(Ran::Done)
}

/// What `restore browse` prints.
fn browse_listing(json: bool, entries: &[restore::BrowseEntry]) -> String {
    if json {
        let mut out = String::from("[");
        for (i, e) in entries.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str(&format!(
                "{{\"path\":\"{}\",\"name\":\"{}\",\"size\":{},\"mtime\":{},\"is_dir\":{}}}",
                e.path.replace('"', "\\\""),
                e.name.replace('"', "\\\""),
                e.size,
                e.mtime,
                e.is_dir
            ));
        }
        out.push_str("]\n");
        return out;
    }
    let mut out = String::new();
    for e in entries {
        let (type_char, size) = if e.is_dir {
            ("d", "-".to_string())
        } else {
            ("-", report::format_bytes(e.size))
        };
        out.push_str(&format!("{type_char} {size:>12} {}\n", e.name));
    }
    out.push_str(&format!("({} entries)\n", entries.len()));
    out
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    let json = cli.json;

    match cli.command {
        // ----- Indexer commands (unchanged) -----
        Commands::Walk {
            target,
            db,
            config,
            no_wait,
        } => {
            let lock = CliLock::production();
            let run = Interactive {
                json,
                no_wait,
                lock: &lock,
                progress: &CliProgress,
            };
            let ran = cmd_walk(&target, &db, &config, &run)?;
            if let Some(code) = ran_exit_code(&ran) {
                std::process::exit(code);
            }
        }
        Commands::Forget {
            pattern,
            db,
            config,
            btrbk_conf,
            dry_run,
        } => {
            let live = forget::live_snapshot_names(&btrbk_conf).unwrap_or_else(|e| {
                eprintln!("Warning: could not read {}: {e}", btrbk_conf.display());
                eprintln!(
                    "Refusing to continue — without the live series list the \
                           guard against deleting an active chain cannot run."
                );
                std::process::exit(2);
            });
            // Retired entries are out of btrbk.conf but their backups are kept
            // until expiry (bd DAS-Backup-Manager-ow2a): without the config the
            // guard is as blind as without btrbk.conf.
            let sources = Config::load(&config)
                .unwrap_or_else(|e| {
                    eprintln!("Warning: could not load {}: {e}", config.display());
                    eprintln!(
                        "Refusing to continue — without the config the guard \
                         against deleting a retired series' kept backups cannot run."
                    );
                    std::process::exit(2);
                })
                .sources;
            let protected = forget::protected_series(&live, &sources);
            let ran = run_deletion(&db, &config, json, dry_run, Deletion::Forget, |_, snaps| {
                Ok(forget::plan_forget(snaps, &pattern, &protected))
            })?;
            if let Some(code) = ran_exit_code(&ran) {
                std::process::exit(code);
            }
        }
        Commands::Purge {
            path,
            db,
            config,
            dry_run,
        } => {
            if !json {
                println!(
                    "Whole snapshots are deleted, on every target and on the source: a file \
                     cannot be removed from inside one.\n\
                     Not touched: the live files (delete them yourself, or the next backup \
                     copies them again), and a target's boot subvolumes, their archives and \
                     static subvolumes."
                );
            }
            // The ids are looked up under the lock the deletion holds: an
            // index job in between could give an id to another snapshot.
            let ran = run_deletion(
                &db,
                &config,
                json,
                dry_run,
                Deletion::Purge,
                |index, snaps| {
                    Ok(forget::plan_purge(
                        snaps,
                        &index.snapshots_containing(&path)?,
                    ))
                },
            )?;
            if let Some(code) = ran_exit_code(&ran) {
                std::process::exit(code);
            }
        }
        Commands::Reindex {
            db,
            config,
            rebuild,
        } => {
            let cfg = Config::load(&config)?;

            // Mounts the DAS targets for the duration, so it takes the same
            // non-blocking interlock as reconcile.
            let locks = match reconcile::try_acquire_locks("btrdasd reindex")? {
                reconcile::LockAttempt::Acquired(locks) => locks,
                reconcile::LockAttempt::Deferred(why) => {
                    println!("Deferred — {why}");
                    return Ok(());
                }
            };

            let progress = CliProgress;
            let mut guard = mount::ensure_targets_mounted(
                &cfg,
                buttered_dasd::raid_guard::Job::Reindex,
                &progress,
                locks.maintenance(),
            )?;
            let database = Database::open(&db)?;
            let verified = checked_roots(&cfg);

            let outcome = (|| -> Result<ReindexOutcome, Box<dyn std::error::Error>> {
                if rebuild {
                    println!("Discarding existing index (backup history preserved)...");
                    database.rebuild_content_tables()?;
                }
                let mut per_target = Vec::new();
                for target in &cfg.targets {
                    let root = std::path::Path::new(&target.mount);
                    if !buttered_dasd::health::is_mountpoint(root) {
                        println!("  {} — not mounted, skipping", target.label);
                        continue;
                    }
                    if verified.refusal_for(root).is_some() {
                        continue; // already said on stderr; the exit reflects it
                    }
                    println!("  {} — indexing {}", target.label, target.mount);
                    let r = buttered_dasd::indexer::walk(root, &database)?;
                    per_target.push((
                        target.label.clone(),
                        r.snapshots_indexed,
                        r.snapshots_discovered,
                        r.presence_recorded,
                    ));
                }
                Ok(per_target)
            })();

            let still_mounted = guard.unmount(&progress);
            let per_target = outcome?;

            let total: usize = per_target.iter().map(|(_, i, _, _)| i).sum();
            if json {
                let parts: Vec<String> = per_target
                    .iter()
                    .map(|(l, i, d, p)| {
                        format!(
                            "{{\"target\":\"{l}\",\"indexed\":{i},\"discovered\":{d},\"copies_recorded\":{p}}}"
                        )
                    })
                    .collect();
                println!(
                    "{{\"rebuild\":{},\"indexed\":{},\"targets\":[{}]}}",
                    rebuild,
                    total,
                    parts.join(",")
                );
            } else {
                println!();
                for (label, indexed, discovered, present) in &per_target {
                    // "0 indexed of 237" alone reads as a failure. It is not: the
                    // same logical snapshot is indexed once, under whichever
                    // target is walked first, and its presence here is recorded
                    // rather than ignored (bd DAS-Backup-Manager-gt0).
                    if *indexed == 0 && *present > 0 {
                        println!(
                            "  {label}: {present} copies recorded of {discovered} on disk \
                             (already indexed from another target)"
                        );
                    } else {
                        println!(
                            "  {label}: {indexed} indexed of {discovered} on disk, \
                             {present} copies recorded"
                        );
                    }
                }
                println!("Total newly indexed: {total}");
            }
            mount::require_released(&still_mounted)?;
            let refused: Vec<String> = verified.refused.iter().map(|(_, w)| w.clone()).collect();
            if let Some(why) = reconcile::failure_error(&refused) {
                return Err(why.into());
            }
        }
        Commands::Reconcile {
            db,
            config,
            dry_run,
            repair,
            forget_root,
        } => {
            let cfg = Config::load(&config)?;

            // A standalone pass mounts the DAS targets, so it must respect the
            // maintenance interlock. Non-blocking: defer rather than delay a backup.
            let locks = match reconcile::try_acquire_locks("btrdasd reconcile")? {
                reconcile::LockAttempt::Acquired(locks) => locks,
                reconcile::LockAttempt::Deferred(why) => {
                    if json {
                        // The reason names the holder as it recorded itself:
                        // escaped by serde, never pasted into JSON by hand.
                        println!("{}", serde_json::json!({ "deferred": true, "reason": why }));
                    } else {
                        println!("Deferred — {why}");
                    }
                    return Ok(());
                }
            };

            let progress = CliProgress;
            let mut guard = mount::ensure_targets_mounted(
                &cfg,
                buttered_dasd::raid_guard::Job::Reconcile,
                &progress,
                locks.maintenance(),
            )?;
            let database = Database::open(&db)?;

            // Failures that must fail the command, but only after the targets
            // are given back: the guard unmounts explicitly, never by Drop.
            let mut failures: Vec<String> = Vec::new();

            if let Some(root) = &forget_root {
                let configured: Vec<String> = cfg.targets.iter().map(|t| t.mount.clone()).collect();
                match reconcile::retire_root(&database, &configured, root, dry_run)? {
                    reconcile::RootRetirement::Refused(why) => {
                        eprintln!("{why}");
                        let still_mounted = guard.unmount(&progress);
                        mount::require_released(&still_mounted)?;
                        return Err(why.into());
                    }
                    reconcile::RootRetirement::NoRows => {
                        println!("No index rows under {root}.");
                    }
                    reconcile::RootRetirement::WouldDrop(n) => {
                        println!("Would drop {n} index rows under {root}.");
                    }
                    reconcile::RootRetirement::Dropped(stats) => println!(
                        "Retired {root}: dropped {} snapshots, {} spans, {} files",
                        stats.snapshots_removed, stats.spans_removed, stats.files_removed
                    ),
                }
            }

            if repair {
                if dry_run {
                    println!("(--repair has no effect with --dry-run)");
                } else {
                    match database.delete_dangling_spans() {
                        Ok((spans, files)) => println!(
                            "Repaired: removed {spans} dangling spans, {files} orphaned files"
                        ),
                        Err(e) => {
                            eprintln!("Repair failed: {e}");
                            failures.push(format!("repair failed: {e}"));
                        }
                    }
                }
            }

            let verified = checked_roots(&cfg);
            failures.extend(verified.refused.iter().map(|(_, why)| why.clone()));
            let outcome = reconcile_index(&database, &cfg, &verified, dry_run);
            let mounted = verified.roots;
            let still_mounted = guard.unmount(&progress);

            let (plan, stats) = outcome?;

            if json {
                println!(
                    "{{\"dry_run\":{},\"mounted_roots\":{},\"doomed\":{},\"present\":{},\"skipped_unmounted\":{},\"skipped_unknown_root\":{},\"snapshots_removed\":{},\"spans_repaired\":{},\"spans_removed\":{},\"files_removed\":{},\"renamed\":{},\"kept\":{}}}",
                    dry_run,
                    mounted.len(),
                    plan.doomed.len(),
                    plan.confirmed_present,
                    plan.skipped_unmounted,
                    plan.skipped_unknown_root,
                    stats.snapshots_removed,
                    stats.spans_repaired,
                    stats.spans_removed,
                    stats.files_removed,
                    plan.renamed.len(),
                    serde_json::json!(plan.kept)
                );
            } else {
                println!("Mounted target roots: {}", mounted.len());
                println!("Confirmed present:    {}", plan.confirmed_present);
                println!("Skipped (unmounted):  {}", plan.skipped_unmounted);
                if plan.skipped_unknown_root > 0 {
                    println!(
                        "Skipped (retired root): {} — under a mount path or source \
                         snapshot directory no longer in config; unreachable by any reconcile, clear with \
                         `btrdasd reindex --rebuild`",
                        plan.skipped_unknown_root
                    );
                }
                for kept in &plan.kept {
                    println!("Kept (cannot tell):   {kept}");
                }
                for (_, path) in &plan.renamed {
                    println!("Source copy gone:     row moves to {path}");
                }
                println!("Stale (absent):       {}", plan.doomed.len());
                if dry_run {
                    println!("\nDry run — nothing was changed.");
                } else if plan.is_empty() {
                    println!("\nIndex already consistent.");
                } else {
                    println!(
                        "\nPruned {} snapshots, renamed {}, repaired {} spans, removed {} spans, dropped {} files.",
                        stats.snapshots_removed,
                        stats.snapshots_renamed,
                        stats.spans_repaired,
                        stats.spans_removed,
                        stats.files_removed
                    );
                }
            }
            mount::require_released(&still_mounted)?;
            if let Some(why) = reconcile::failure_error(&failures) {
                return Err(why.into());
            }
        }
        Commands::Search { query, db, limit } => {
            let database = Database::open(&db)?;
            let results = database.search(&query, limit)?;
            if json {
                print!("[");
                for (i, r) in results.iter().enumerate() {
                    if i > 0 {
                        print!(",");
                    }
                    print!(
                        "{{\"path\":\"{}\",\"size\":{},\"mtime\":{},\"first_snap\":\"{}\",\"last_snap\":\"{}\"}}",
                        r.path.replace('"', "\\\""),
                        r.size,
                        r.mtime,
                        r.first_snap.replace('"', "\\\""),
                        r.last_snap.replace('"', "\\\"")
                    );
                }
                println!("]");
            } else if results.is_empty() {
                println!("No matches for '{}'", query);
            } else {
                for r in &results {
                    println!(
                        "{}\t{}\t{}\t{}\t{}",
                        r.path, r.size, r.mtime, r.first_snap, r.last_snap
                    );
                }
                println!("({} results)", results.len());
            }
        }
        Commands::List { snapshot, db } => {
            let database = Database::open(&db)?;
            let files = database.list_files_in_snapshot(&snapshot)?;
            if json {
                print!("[");
                for (i, f) in files.iter().enumerate() {
                    if i > 0 {
                        print!(",");
                    }
                    print!("\"{}\"", f.path.replace('"', "\\\""));
                }
                println!("]");
            } else {
                for f in &files {
                    println!("{}", f.path);
                }
                println!("({} files)", files.len());
            }
        }
        Commands::Info { db } => {
            let database = Database::open(&db)?;
            let stats = database.get_stats()?;
            if json {
                println!(
                    "{{\"snapshots\":{},\"files\":{},\"spans\":{},\"db_size\":{}}}",
                    stats.snapshot_count, stats.file_count, stats.span_count, stats.db_size
                );
            } else {
                println!("Snapshots:  {}", stats.snapshot_count);
                println!("Files:      {}", stats.file_count);
                println!("Spans:      {}", stats.span_count);
                println!("DB size:    {} bytes", stats.db_size);
            }
        }
        Commands::Setup(args) => {
            setup::run(args)?;
        }

        // ----- Config commands -----
        Commands::Config { action } => match action {
            ConfigAction::DumpEnv { config } => {
                let cfg = Config::load(&config)?;
                print!("{}", setup::env_export::dump_env(&cfg));
                print!("{}", setup::env_export::local_docs_env(&cfg, &config));
            }
            ConfigAction::Show { config } => {
                let cfg = Config::load(&config)?;
                println!("{}", cfg.to_toml()?);
            }
            ConfigAction::Validate { config } => {
                let text = std::fs::read_to_string(&config)?;
                let cfg = Config::from_toml(&text)?;
                // A key nothing reads (a typo the save keeps): a warning,
                // never an error — a newer version's keys belong in the file.
                for w in buttered_dasd::config::unknown_key_warnings(&text)? {
                    eprintln!("Warning: {w}");
                }
                let errors = cfg.validate();
                if errors.is_empty() {
                    println!("Config is valid.");
                } else {
                    for e in &errors {
                        eprintln!("  - {e}");
                    }
                    std::process::exit(1);
                }
            }
            ConfigAction::Edit { config } => {
                let editor = std::env::var("EDITOR").unwrap_or_else(|_| "vi".to_string());
                let status = std::process::Command::new(&editor).arg(&config).status()?;
                if !status.success() {
                    eprintln!("Editor exited with non-zero status");
                    std::process::exit(1);
                }
            }
            ConfigAction::DeriveRecovery {
                from,
                booted_uuid,
                out,
            } => {
                let cfg = Config::load(&from)?;
                let derived = match cfg.derive_recovery(&booted_uuid) {
                    Ok(d) => d,
                    Err(e) => {
                        eprintln!("derive-recovery: {e}");
                        std::process::exit(1);
                    }
                };
                let errors = derived.validate();
                if !errors.is_empty() {
                    for e in &errors {
                        eprintln!("derive-recovery: derived configuration is invalid: {e}");
                    }
                    std::process::exit(1);
                }
                let text = derived.to_toml()?;
                match out {
                    Some(path) => derived.save(&path)?,
                    None => print!("{text}"),
                }
            }
        },

        // ----- Backup commands -----
        Commands::Backup { action } => match action {
            BackupAction::Run {
                config,
                dry_run,
                full,
                sources,
                targets,
            } => {
                let cfg = Config::load(&config)?;
                let options = backup_run_options(dry_run, full, sources, targets);
                let progress = CliProgress;
                // The same job the GUI runs (`backup::run_backup_job`): the
                // interlock (bd DAS-Backup-Manager-pe6), subvolume sync, mounts,
                // btrbk, unmount, report, record. The sync report goes to the
                // progress log (stderr), so stdout stays what it was.
                let outcome = backup::run_backup_job(
                    &backup::SystemBackupHost::new(&config, "btrdasd backup run"),
                    cfg,
                    options,
                    &progress,
                );
                // 0 ran clean (or declined), 3 began and something failed or
                // aborted, 1 could not start: the doctor's rule (bd `vzsu`).
                let exit_code = outcome.exit_code();
                let result = match outcome {
                    backup::BackupJobOutcome::Declined(line) => {
                        println!("{line}");
                        return Ok(());
                    }
                    // Could not start (1) or began and stopped on a target's or
                    // a source's state (3, recorded as a failed run): the
                    // reason on stderr, the doctor's exit rule.
                    stopped @ (backup::BackupJobOutcome::CouldNotStart(_)
                    | backup::BackupJobOutcome::Aborted(_)) => {
                        let (_, why) = stopped.finish_line(dry_run);
                        eprintln!("Error: {why}");
                        std::process::exit(exit_code);
                    }
                    backup::BackupJobOutcome::Ran(result) => result,
                };
                progress.on_complete(result.success, &backup::backup_summary(&result, dry_run));

                if json {
                    println!("{}", backup_run_json(&result));
                } else {
                    print!("{}", backup_run_text(&result));
                    for e in &result.errors {
                        eprintln!("  ERROR: {e}");
                    }
                }
                // A failed sync or a target left mounted did not stop the run;
                // it is in the result, so the command fails (3) once the run
                // has finished and been recorded.
                if let Some(code) = backup_run_exit(exit_code) {
                    std::process::exit(code);
                }
            }
            BackupAction::Snapshot { config, sources } => {
                let cfg = Config::load(&config)?;
                run_manual_step_cli(
                    &config,
                    &cfg,
                    "btrdasd backup snapshot",
                    &backup::ManualStep::Snapshot {
                        sources: flag_selection(sources),
                    },
                )?;
            }
            BackupAction::Send { config, targets } => {
                let cfg = Config::load(&config)?;
                run_manual_step_cli(
                    &config,
                    &cfg,
                    "btrdasd backup send",
                    &backup::ManualStep::Send { targets },
                )?;
            }
            BackupAction::Static { config, dry_run } => {
                let cfg = Config::load(&config)?;
                if std::env::var_os(backup::DELEGATED_SINGLETON_FD_ENV).is_some() {
                    // Run by backup-run.sh, which holds the singleton and the
                    // maintenance lock, has mounted and verified the targets
                    // and handed its hold down: like `subvol expire`, nothing
                    // is locked, mounted or synced here.
                    let _singleton = singleton_for_subvol_cli();
                    let sources: Vec<String> =
                        cfg.sources.iter().map(|s| s.label.clone()).collect();
                    let targets: Vec<String> =
                        cfg.targets.iter().map(|t| t.label.clone()).collect();
                    let verify = |t: &[buttered_dasd::config::Target], l: &[String]| {
                        mount::verify_write_targets(t, l, &CliProgress)
                    };
                    let outcome = buttered_dasd::static_send::run(
                        &cfg,
                        &sources,
                        &targets,
                        dry_run,
                        &buttered_dasd::static_send::Env {
                            runner: &buttered_dasd::fsutil::SystemRunner,
                            is_mountpoint: &health::is_mountpoint,
                            verify: &verify,
                        },
                    );
                    print!("{}", outcome.section(dry_run));
                    if outcome.failed() {
                        std::process::exit(1);
                    }
                } else {
                    // A hand run: as `backup send`, the locks, the mounts
                    // and the sync are this command's, and given back.
                    run_manual_step_cli(
                        &config,
                        &cfg,
                        "btrdasd backup static",
                        &backup::ManualStep::Static { dry_run },
                    )?;
                }
            }
            BackupAction::BootArchive { config } => {
                let cfg = Config::load(&config)?;
                // Bad boot input refuses before any lock or mount: nothing to
                // take back, and 1, "could not start" (bd
                // DAS-Backup-Manager-2jkw). `archive_boot` checks it again.
                // Disabled is checked first there too: then nothing is done.
                let bad = if cfg.boot.enabled {
                    cfg.boot_input_errors()
                } else {
                    Vec::new()
                };
                if !bad.is_empty() {
                    for e in &bad {
                        eprintln!("Error: {e}");
                    }
                    std::process::exit(1);
                }
                let progress = CliProgress;
                // Manual backups mount and unmount the DAS filesystems, so they
                // join the same interlock as the scheduled path (bd DAS-Backup-Manager-pe6).
                let locks =
                    match backup::acquire_manual_locks("btrdasd backup boot-archive", &progress)? {
                        BackupLockAttempt::Acquired(locks) => locks,
                        BackupLockAttempt::AlreadyRunning => {
                            println!("{}", backup::declined_line());
                            return Ok(());
                        }
                    };
                // The locks are held, so the command has begun: targets that
                // will not mount are a target's state, 3 as `backup run`
                // classifies it, not 1 ("could not start").
                let mut guard = match mount::ensure_targets_mounted(
                    &cfg,
                    buttered_dasd::raid_guard::Job::BootArchive,
                    &progress,
                    locks.maintenance(),
                ) {
                    Ok(guard) => guard,
                    Err(why) => {
                        eprintln!("Error: {why}");
                        std::process::exit(backup::BootStep::mount_failure_exit_code());
                    }
                };
                let step = buttered_dasd::backup::archive_boot(&cfg, &progress);
                let still_mounted = guard.unmount(&progress);
                println!("Boot subvolumes: {}", step.row());
                if let backup::BootStep::Ran(o) = &step {
                    for f in &o.failures {
                        println!("  FAIL  {f}");
                    }
                    for w in &o.warnings {
                        println!("  WARN  {w}");
                    }
                }
                // The script's and the doctor's rule: 3 = it began and
                // something failed (the step, or giving the mounts back);
                // 1 stays "could not start".
                let released = mount::require_released(&still_mounted);
                if let Err(why) = &released {
                    eprintln!("Error: {why}");
                }
                if let Some(code) = step.exit_code(released.is_ok()) {
                    std::process::exit(code);
                }
            }
            BackupAction::MountTarget {
                label,
                read_only,
                config,
            } => {
                std::process::exit(cmd_mount_target(&label, &config, read_only));
            }
            BackupAction::RaidCheck { label, config } => {
                std::process::exit(cmd_raid_check(&label, &config));
            }
            BackupAction::ClearTarget {
                label,
                leftover,
                report_only,
                config,
            } => {
                std::process::exit(cmd_clear_target(&label, &config, leftover, report_only));
            }
            BackupAction::BootPlan { config } => {
                let cfg = Config::load(&config).unwrap_or_else(|e| {
                    eprintln!("Error: cannot read {}: {e}", config.display());
                    std::process::exit(2);
                });
                let plan = match backup::boot_plan(&cfg) {
                    Ok(plan) => plan,
                    Err(why) => {
                        eprintln!("{why}");
                        std::process::exit(2);
                    }
                };
                let mut lines = Vec::new();
                for item in &plan {
                    match backup::boot_plan_line(item) {
                        Ok(line) => lines.push(line),
                        Err(why) => {
                            eprintln!("{why}");
                            std::process::exit(2);
                        }
                    }
                }
                for line in lines {
                    println!("{line}");
                }
            }
            BackupAction::Report { db, limit } => {
                let database = Database::open(&db)?;
                let runs = database.get_backup_history(limit)?;
                if json {
                    print!("[");
                    for (i, run) in runs.iter().enumerate() {
                        if i > 0 {
                            print!(",");
                        }
                        print!(
                            "{{\"id\":{},\"timestamp\":\"{}\",\"mode\":\"{}\",\"success\":{},\"duration_secs\":{},\"snaps_created\":{},\"snaps_sent\":{},\"bytes_sent\":{}}}",
                            run.id,
                            run.timestamp,
                            run.mode,
                            run.success,
                            run.duration_secs,
                            serde_json::Value::from(run.snaps_created),
                            serde_json::Value::from(run.snaps_sent),
                            serde_json::Value::from(run.bytes_sent)
                        );
                    }
                    println!("]");
                } else if runs.is_empty() {
                    println!("No backup history found.");
                } else {
                    println!(
                        "{:<20} {:<12} {:<8} {:<10} {:<8} {:<8}",
                        "Timestamp", "Mode", "Status", "Duration", "Created", "Sent"
                    );
                    println!("{}", "-".repeat(70));
                    for run in &runs {
                        println!(
                            "{:<20} {:<12} {:<8} {:<10} {:<8} {:<8}",
                            run.timestamp,
                            run.mode,
                            if run.success { "OK" } else { "FAIL" },
                            format!("{}s", run.duration_secs),
                            report::format_count(run.snaps_created),
                            report::format_count(run.snaps_sent)
                        );
                    }
                }
            }
            BackupAction::RecordRun {
                db,
                success,
                mode,
                snaps_created,
                snaps_sent,
                // Said, never implied: clap takes either both counts or this
                // flag and never both, so the counts are None exactly when it
                // was given — the unknown the row then stores as NULL.
                counts_unknown: _,
                // The same for the size: None exactly when this flag was given.
                bytes_unknown: _,
                bytes_sent,
                duration_secs,
                errors,
            } => {
                use buttered_dasd::db::NewBackupRun;
                let database = Database::open(&db)?;
                let timestamp = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)?
                    .as_secs() as i64;
                let error_list: Vec<String> = if errors.is_empty() {
                    Vec::new()
                } else {
                    errors.split('\n').map(|s| s.to_string()).collect()
                };
                let id = database.insert_backup_run(&NewBackupRun {
                    timestamp,
                    success,
                    mode: &mode,
                    snaps_created,
                    snaps_sent,
                    bytes_sent,
                    duration_secs,
                    errors: &error_list,
                })?;
                if json {
                    println!("{{\"id\":{id},\"timestamp\":{timestamp}}}");
                } else {
                    println!("Recorded backup run (id={id})");
                }
            }
        },

        // ----- Restore commands -----
        Commands::Restore { action } => {
            let lock = CliLock::production();
            let interactive = |no_wait| Interactive {
                json,
                no_wait,
                lock: &lock,
                progress: &CliProgress,
            };
            let ran = match action {
                RestoreAction::File {
                    snapshot,
                    dest,
                    files,
                    config,
                    no_wait,
                } => cmd_restore_file(&snapshot, &dest, &files, &config, &interactive(no_wait))?,
                RestoreAction::Snapshot {
                    snapshot,
                    dest,
                    config,
                    no_wait,
                } => cmd_restore_snapshot(&snapshot, &dest, &config, &interactive(no_wait))?,
                RestoreAction::Browse {
                    snapshot,
                    prefix,
                    config,
                    no_wait,
                } => cmd_restore_browse(
                    &snapshot,
                    prefix.as_deref(),
                    &config,
                    &interactive(no_wait),
                )?,
            };
            if let Some(code) = ran_exit_code(&ran) {
                std::process::exit(code);
            }
        }

        // ----- Schedule commands -----
        Commands::Schedule { action } => match action {
            ScheduleAction::Show { config } => {
                let cfg = Config::load(&config)?;
                let info = schedule::get_schedule(&cfg)?;
                if json {
                    println!(
                        "{{\"incremental_time\":\"{}\",\"full_schedule\":\"{}\",\"delay_min\":{},\"enabled\":{},\"next_incremental\":{},\"next_full\":{}}}",
                        info.incremental_time,
                        info.full_schedule,
                        info.delay_min,
                        info.enabled,
                        info.next_incremental
                            .as_ref()
                            .map_or("null".to_string(), |s| format!("\"{s}\"")),
                        info.next_full
                            .as_ref()
                            .map_or("null".to_string(), |s| format!("\"{s}\""))
                    );
                } else {
                    println!("Incremental: {} (daily)", info.incremental_time);
                    println!("Full:        {}", info.full_schedule);
                    println!("Delay:       {} min randomized", info.delay_min);
                    println!(
                        "Status:      {}",
                        if info.enabled { "enabled" } else { "disabled" }
                    );
                    if let Some(next) = &info.next_incremental {
                        println!("Next incr:   {next}");
                    }
                    if let Some(next) = &info.next_full {
                        println!("Next full:   {next}");
                    }
                }
            }
            ScheduleAction::Set {
                config,
                incremental,
                full,
                delay,
            } => {
                edit_config_cli(|| {
                    let mut cfg = Config::load(&config)?;
                    schedule::set_schedule(
                        &mut cfg,
                        incremental.as_deref(),
                        full.as_deref(),
                        delay,
                    )?;
                    // Edited in place like every other save: comments and keys
                    // this version does not know stay (bd DAS-Backup-Manager-28il).
                    cfg.save(&config)
                })?;
                println!("Schedule updated. Config written to {}", config.display());
            }
            ScheduleAction::Enable { config } => {
                let cfg = Config::load(&config)?;
                schedule::set_enabled(&cfg, true)?;
                println!("Scheduled backups enabled.");
            }
            ScheduleAction::Disable { config } => {
                let cfg = Config::load(&config)?;
                schedule::set_enabled(&cfg, false)?;
                println!("Scheduled backups disabled.");
            }
            ScheduleAction::Next { config } => {
                let cfg = Config::load(&config)?;
                let info = schedule::get_schedule(&cfg)?;
                if json {
                    println!(
                        "{{\"next_incremental\":{},\"next_full\":{}}}",
                        info.next_incremental
                            .as_ref()
                            .map_or("null".to_string(), |s| format!("\"{s}\"")),
                        info.next_full
                            .as_ref()
                            .map_or("null".to_string(), |s| format!("\"{s}\""))
                    );
                } else {
                    match &info.next_incremental {
                        Some(next) => println!("Next incremental: {next}"),
                        None => println!("Next incremental: not scheduled"),
                    }
                    match &info.next_full {
                        Some(next) => println!("Next full:        {next}"),
                        None => println!("Next full:        not scheduled"),
                    }
                }
            }
        },

        // ----- Subvol commands -----
        Commands::Docs {
            action:
                DocsAction::Refresh {
                    config,
                    dir,
                    templates,
                    check,
                },
        } => {
            let run = || -> Result<i32, String> {
                let cfg = Config::load(&config).map_err(|e| e.to_string())?;
                let dir = match dir {
                    Some(d) => d,
                    None => buttered_dasd::config::local_docs_dir(&cfg, &config)?,
                };
                let runner = buttered_dasd::fsutil::SystemRunner;
                let probe = buttered_dasd::local_docs::Probe::system(&runner);
                let default_templates = PathBuf::from("/usr/share/das-backup/docs");
                let templates =
                    templates.or_else(|| default_templates.is_dir().then_some(default_templates));
                let reports = buttered_dasd::doc_templates::refresh_all(
                    &cfg,
                    templates.as_deref(),
                    &dir,
                    !check,
                    &probe,
                )?;
                for r in &reports {
                    use buttered_dasd::local_docs::DocOutcome;
                    let p = r.path.display();
                    match &r.outcome {
                        DocOutcome::Current => println!("current      {p}"),
                        DocOutcome::Updated if check => println!("would update {p}"),
                        DocOutcome::Updated => println!("updated      {p}"),
                        DocOutcome::Refused(why) => println!("REFUSED      {p}: {why}"),
                    }
                }
                for note in probe.notes() {
                    println!("not read     {note}");
                }
                Ok(buttered_dasd::local_docs::exit_code(&reports, !check))
            };
            match run() {
                Ok(0) => {}
                Ok(code) => std::process::exit(code),
                Err(why) => {
                    eprintln!("btrdasd docs refresh: {why}");
                    std::process::exit(2);
                }
            }
        }
        Commands::Subvol { action } => match action {
            SubvolAction::List { config } => {
                let cfg = Config::load(&config)?;
                let subs = subvol::list_subvolumes(&cfg);
                if json {
                    print!("[");
                    for (i, sv) in subs.iter().enumerate() {
                        if i > 0 {
                            print!(",");
                        }
                        print!(
                            "{{\"source\":\"{}\",\"name\":\"{}\"}}",
                            sv.source_label, sv.name
                        );
                    }
                    println!("]");
                } else {
                    println!("{:<16} Subvolume", "Source");
                    println!("{}", "-".repeat(32));
                    for sv in &subs {
                        println!("{:<16} {}", sv.source_label, sv.name);
                    }
                }
            }
            SubvolAction::Add {
                source,
                name,
                config,
            } => {
                edit_config_cli(|| {
                    let mut cfg = Config::load(&config)?;
                    subvol::add_subvolume(&mut cfg, &source, &name)?;
                    buttered_dasd::btrbk_conf::save_config_and_btrbk_conf(&cfg, &config)
                })?;
                println!("Added subvolume '{name}' to source '{source}'.");
            }
            SubvolAction::Remove {
                source,
                name,
                config,
            } => {
                edit_config_cli(|| {
                    let mut cfg = Config::load(&config)?;
                    subvol::remove_subvolume(&mut cfg, &source, &name)?;
                    buttered_dasd::btrbk_conf::save_config_and_btrbk_conf(&cfg, &config)
                })?;
                println!("Removed subvolume '{name}' from source '{source}'.");
            }
            SubvolAction::Coverage { action } => {
                let (code, out, err) = match action {
                    CoverageAction::Accept {
                        volume,
                        subvolume,
                        target,
                        all: _,
                        db,
                    } => buttered_dasd::coverage::accept_command(
                        &db,
                        volume.as_deref(),
                        subvolume.as_deref(),
                        target.as_deref(),
                        &buttered_dasd::coverage::now_rfc3339(),
                    ),
                    CoverageAction::List { db } => buttered_dasd::coverage::list_command(&db, json),
                };
                print!("{out}");
                eprint!("{err}");
                if code != 0 {
                    std::process::exit(code);
                }
            }
            SubvolAction::Sync {
                config,
                dry_run,
                render_btrbk_conf,
                db,
                record_coverage,
            } => {
                // Its report is text only; a flag accepted and ignored is a
                // defect (fail-silent.md #4, bd DAS-Backup-Manager-sp78.3).
                if json {
                    eprintln!(
                        "Error: subvol sync has no JSON output; run it without --json \
                         (its report is the SUBVOLUME SYNC text the backup run reads)"
                    );
                    std::process::exit(2);
                }
                // Held to the end of this arm: through the sync's read and
                // write of config.toml and btrbk.conf (bd DAS-Backup-Manager-5237.9).
                let _singleton = singleton_for_subvol_cli();
                let coverage = if record_coverage {
                    buttered_dasd::adopt::CoverageMode::Record { db: &db }
                } else {
                    buttered_dasd::adopt::CoverageMode::Compare { db: &db }
                };
                let outcome = match buttered_dasd::adopt::sync_subvolumes(
                    &config,
                    dry_run,
                    &buttered_dasd::caldate::today(),
                    &buttered_dasd::fsutil::SystemRunner,
                    &buttered_dasd::health::is_mountpoint,
                    coverage,
                ) {
                    Ok(outcome) => outcome,
                    Err(e) => {
                        eprintln!("Error: {e}");
                        std::process::exit(2);
                    }
                };
                print!(
                    "{}",
                    buttered_dasd::adopt::format_sync_report(&outcome, dry_run)
                );
                let mut failed = outcome.failed();
                if let Some(path) = &render_btrbk_conf
                    && let Err(e) = buttered_dasd::adopt::write_planned_btrbk_conf(&outcome, path)
                {
                    eprintln!("Error: {e}");
                    failed = true;
                }
                if failed {
                    std::process::exit(1);
                }
            }
            SubvolAction::Expire {
                config,
                db,
                dry_run,
            } => {
                // Held to the end of this arm: through expiry's read of
                // config.toml, its deletions and its save (bd
                // DAS-Backup-Manager-5237.9).
                let _singleton = singleton_for_subvol_cli();
                let outcome = match buttered_dasd::expire::expire_retired(
                    &config,
                    &db,
                    dry_run,
                    &buttered_dasd::caldate::today(),
                    &buttered_dasd::fsutil::SystemRunner,
                    &buttered_dasd::health::is_mountpoint,
                ) {
                    Ok(outcome) => outcome,
                    Err(e) => {
                        eprintln!("Error: {e}");
                        std::process::exit(2);
                    }
                };
                print!(
                    "{}",
                    buttered_dasd::expire::format_expire_report(&outcome, dry_run)
                );
                if expire_failed(
                    outcome.failed(),
                    &outcome.deleted_paths(),
                    &outcome.indexed_deleted_paths(),
                    &db,
                ) {
                    std::process::exit(1);
                }
                if outcome.held_by_clock_gap() {
                    std::process::exit(EXPIRE_HELD_BY_CLOCK_GAP);
                }
            }
        },

        // ----- Health command -----
        Commands::Health { config } => {
            let cfg = Config::load(&config)?;
            let report = buttered_dasd::health::get_health(&cfg)?;
            if json {
                print!("{{\"status\":\"");
                match report.status {
                    HealthStatus::Healthy => print!("healthy"),
                    HealthStatus::Warning => print!("warning"),
                    HealthStatus::Critical => print!("critical"),
                }
                print!("\",\"last_backup\":");
                match &report.last_backup {
                    Some(lb) => print!("\"{lb}\""),
                    None => print!("null"),
                }
                print!(",\"targets\":[");
                for (i, t) in report.targets.iter().enumerate() {
                    if i > 0 {
                        print!(",");
                    }
                    let scrub_status = match t.scrub.status {
                        health::ScrubHealthStatus::NotApplicable => "not_applicable",
                        health::ScrubHealthStatus::NeverScrubbed => "never_scrubbed",
                        health::ScrubHealthStatus::Unresolved => "unresolved",
                        health::ScrubHealthStatus::Ok => "ok",
                        health::ScrubHealthStatus::Warn => "warn",
                        health::ScrubHealthStatus::Fail => "fail",
                    };
                    print!(
                        "{{\"label\":\"{}\",\"serial\":\"{}\",\"mounted\":{},\"total_bytes\":{},\"used_bytes\":{},\"snapshot_count\":{},\"smart_status\":{},\"scrub\":{{\"status\":\"{}\",\"age_days\":{},\"last_outcome\":{},\"error_total\":{}}}}}",
                        t.label,
                        t.serial,
                        t.mounted,
                        t.total_bytes,
                        t.used_bytes,
                        t.snapshot_count
                            .map_or("null".to_string(), |c| c.to_string()),
                        t.smart_status
                            .as_ref()
                            .map_or("null".to_string(), |s| format!("\"{s}\"")),
                        scrub_status,
                        t.scrub
                            .age_days
                            .map_or("null".to_string(), |a| a.to_string()),
                        t.scrub
                            .last_outcome
                            .as_ref()
                            .map_or("null".to_string(), |o| format!("\"{o}\"")),
                        t.scrub
                            .error_total
                            .map_or("null".to_string(), |e| e.to_string()),
                    );
                }
                print!(
                    "],\"recovery_os\":{}",
                    serde_json::Value::from(report.recovery_os.clone())
                );
                print!(",\"warnings\":[");
                for (i, w) in report.warnings.iter().enumerate() {
                    if i > 0 {
                        print!(",");
                    }
                    print!("\"{}\"", w.replace('"', "\\\""));
                }
                println!("]}}");
            } else {
                let status_str = match report.status {
                    HealthStatus::Healthy => "HEALTHY",
                    HealthStatus::Warning => "WARNING",
                    HealthStatus::Critical => "CRITICAL",
                };
                println!("Backup System Health: {status_str}");
                println!();
                if let Some(lb) = &report.last_backup {
                    // `last_backup` is UTC (health::format_epoch_minutes); say so,
                    // or 22:02 reads as ten at night on a host six hours behind.
                    println!("Last backup: {lb} UTC");
                }
                println!();
                println!(
                    "{:<16} {:<12} {:>10} {:>10} {:>6} {:<10} {:<15} {:>5}",
                    "Target", "Serial", "Used", "Total", "Use%", "SMART", "Scrub", "Age"
                );
                println!("{}", "-".repeat(90));
                for t in &report.targets {
                    let scrub_word = match t.scrub.status {
                        health::ScrubHealthStatus::NotApplicable => "-",
                        health::ScrubHealthStatus::NeverScrubbed => "NEVER SCRUBBED",
                        health::ScrubHealthStatus::Unresolved => "UNRESOLVED",
                        health::ScrubHealthStatus::Ok => "OK",
                        health::ScrubHealthStatus::Warn => "WARN",
                        health::ScrubHealthStatus::Fail => "FAIL",
                    };
                    let scrub_age = t
                        .scrub
                        .age_days
                        .map(|a| format!("{a}d"))
                        .unwrap_or_else(|| "-".to_string());
                    if !t.mounted {
                        println!(
                            "{:<16} {:<12} {:>10} {:>10} {:>6} {:<10} {:<15} {:>5}",
                            t.label, t.serial, "-", "-", "-", "not mounted", scrub_word, scrub_age
                        );
                        continue;
                    }
                    println!(
                        "{:<16} {:<12} {:>10} {:>10} {:>5.1}% {:<10} {:<15} {:>5}",
                        t.label,
                        t.serial,
                        buttered_dasd::report::format_bytes(t.used_bytes),
                        buttered_dasd::report::format_bytes(t.total_bytes),
                        t.usage_percent(),
                        t.smart_status.as_deref().unwrap_or("N/A"),
                        scrub_word,
                        scrub_age
                    );
                }
                if !report.recovery_os.is_empty() {
                    println!();
                    println!("Recovery OS:");
                    for line in &report.recovery_os {
                        println!("  {line}");
                    }
                }
                if !report.warnings.is_empty() {
                    println!();
                    println!("Warnings:");
                    for w in &report.warnings {
                        println!("  - {w}");
                    }
                }
            }
        }

        // ----- Recovery OS commands -----
        Commands::RecoveryOs { action } => {
            std::process::exit(run_recovery_os(action, json));
        }

        // ----- Scrub commands -----
        Commands::Raid { action } => match action {
            RaidAction::Accept { label, config, db } => {
                std::process::exit(cmd_raid_accept(&label, &config, &db));
            }
        },
        Commands::Scrub { action } => match action {
            ScrubAction::Run { config } => {
                let cfg = Config::load(&config)?;
                if !cfg.scrub.enabled {
                    eprintln!(
                        "NOTE: [scrub].enabled = false in {} — proceeding anyway. \
                         'btrdasd scrub run' is a manual/forced invocation; the enabled \
                         flag only gates the scheduled systemd timer, never a direct run.",
                        config.display()
                    );
                }
                let progress = CliProgress;
                let pass = scrub::run_scrub_pass(
                    &cfg,
                    &|| Config::load(&config).map_err(|e| e.to_string()),
                    &progress,
                )?;
                let exit_code = exit_code_for_pass(&pass);
                let interrupted = pass.interrupted_by();
                let status_word = match (pass.status, interrupted) {
                    (_, Some(_)) => "interrupted",
                    (scrub::PassStatus::Completed, None) => "completed",
                    (scrub::PassStatus::Skipped, None) => "skipped",
                    (scrub::PassStatus::Paused, None) => "paused",
                };
                if json {
                    println!(
                        "{{\"status\":\"{}\",\"success\":{},\"targets_attempted\":{},\"targets_failed\":{}}}",
                        status_word,
                        pass.success(),
                        pass.results.len(),
                        pass.failed_count(),
                    );
                } else {
                    print!("{}", scrub::format_scrub_run(&pass, status_word));
                    if !pass.success() && exit_code == 0 {
                        // The pass ran (exit 0) despite failures — make sure a
                        // console reader isn't misled by the exit code alone.
                        // When exit_code is nonzero instead (nothing was ever
                        // resolvable), the exit code itself already signals
                        // the problem, so this note would be redundant there.
                        println!(
                            "NOTE: failures were detected in the pass above (per-FS errors, \
                             aborted scrubs, or unmount problems) — this is reported via the \
                             FAILURE email and health Critical escalation, not via this \
                             command's exit code. See 'btrdasd scrub status' or 'btrdasd health'."
                        );
                    }
                }
                if let Some(signal) = interrupted {
                    // The pass has recorded the stop; now end as the signal
                    // would have, so the supervisor sees what it always saw.
                    scrub::die_of_signal(signal);
                }
                std::process::exit(exit_code);
            }
            ScrubAction::Status { config } => {
                let cfg = Config::load(&config)?;
                let (views, warning) = gather_scrub_status(&cfg);
                if let Some(w) = &warning {
                    eprintln!("  [WARN]  {w}");
                }
                if json {
                    print!("[");
                    for (i, v) in views.iter().enumerate() {
                        if i > 0 {
                            print!(",");
                        }
                        print!("{}", scrub_target_json(v));
                    }
                    println!("]");
                } else {
                    print!("{}", format_scrub_status(&views, &cfg));
                }
            }
            ScrubAction::Pause => std::process::exit(run_scrub_pause(json)),
            ScrubAction::Resume => std::process::exit(run_scrub_resume(json)),
            ScrubAction::Cancel { config } => {
                let cfg = Config::load(&config)?;
                match cancel_running_scrub(&cfg) {
                    Ok(msg) => {
                        if json {
                            println!("{{\"message\":\"{}\"}}", msg.replace('"', "\\\""));
                        } else {
                            println!("{msg}");
                        }
                    }
                    Err(e) => {
                        eprintln!("Error: {e}");
                        std::process::exit(1);
                    }
                }
            }
        },

        // ----- Doctor command -----
        Commands::Doctor {
            check_drift: _,
            email,
            config,
        } => {
            let cfg = match Config::load(&config) {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("Error: could not load config {}: {e}", config.display());
                    std::process::exit(2);
                }
            };
            let progress = CliProgress;
            let outcome = match doctor::run_drift_check(&cfg, &progress) {
                Ok(o) => o,
                Err(e) => {
                    eprintln!("Error: {e}");
                    if email {
                        let failure_text = doctor::format_could_not_run(&e.to_string());
                        eprintln!(
                            "{}",
                            email_doctor_report(&failure_text, &cfg, true, &report::MAILX)
                        );
                    }
                    std::process::exit(2);
                }
            };

            let exit_code = exit_code_for_doctor(&outcome);

            match &outcome {
                doctor::DoctorOutcome::Deferred { reason } => {
                    if json {
                        println!("{}", doctor_json(&outcome)?);
                    } else {
                        println!("{reason}");
                    }
                }
                doctor::DoctorOutcome::Ran(dr) => {
                    if json {
                        println!("{}", doctor_json(&outcome)?);
                    } else {
                        print!("{}", doctor::format_report(dr));
                    }

                    if email && (!dr.ran() || dr.not_clean()) {
                        let email_text = doctor::format_report(dr);
                        eprintln!(
                            "{}",
                            email_doctor_report(&email_text, &cfg, false, &report::MAILX)
                        );
                    }
                }
            }

            std::process::exit(exit_code);
        }

        // ----- Completions command -----
        Commands::Completions { shell } => {
            let mut cmd = Cli::command();
            generate(shell, &mut cmd, "btrdasd", &mut std::io::stdout());
        }
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use buttered_dasd::config::{Retention, Target, TargetRole};
    use std::sync::Mutex;

    /// Serializes tests that mutate process-wide env vars
    /// (`DAS_SCRUB_STATE` / `DAS_BTRFS_STATUS_DIR`) — `cargo test` runs test
    /// functions in parallel by default within one binary.
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    fn accepted_fixture(warnings: &[&str]) -> mount::RaidAccepted {
        use buttered_dasd::raid_guard::{Accepted, PeriodMember, Record, State};
        let pm = |devid, u: &str| PeriodMember {
            devid,
            dev_uuid: u.into(),
            generation: 9,
        };
        let rec = |members, rejected| Record {
            fsid: "fs".into(),
            state: State::Settled,
            members,
            since: 1,
            last: 2,
            rejoined: None,
            rejected,
        };
        mount::RaidAccepted {
            accepted: Accepted {
                before: rec(vec![pm(1, "aa")], vec![]),
                after: rec(vec![pm(1, "aa")], vec![pm(2, "bb"), pm(3, "cc")]),
                explanation: String::new(),
                diverged: false,
            },
            warnings: warnings.iter().map(|w| w.to_string()).collect(),
        }
    }

    #[test]
    fn raid_accept_success_exits_0_naming_kept_and_refused() {
        // bd su1b.33
        let (code, out, err) = raid_accept_outcome("t1", &Ok(accepted_fixture(&["no journal"])));
        assert_eq!(code, 0);
        assert_eq!(
            out,
            "Accepted: target 't1' now runs on devid 1 aa; devid 2 bb, devid 3 cc refused until wiped or removed from the filesystem."
        );
        assert_eq!(err, vec!["WARNING: no journal".to_string()]);
    }

    #[test]
    fn raid_accept_failure_exits_1_with_the_reason_and_no_stdout() {
        let (code, out, err) = raid_accept_outcome("t1", &Err("split brain gone".into()));
        assert_eq!(code, 1);
        assert_eq!(out, "");
        assert_eq!(err, vec!["Error: split brain gone".to_string()]);
    }

    #[test]
    fn terminal_answer_reads_only_from_a_terminal() {
        let mut out = Vec::new();
        let mut input = std::io::Cursor::new(b"t1\nrest\n".to_vec());
        assert_eq!(
            terminal_answer("why", "label: ", true, &mut input, &mut out).as_deref(),
            Ok("t1\n")
        );
        assert_eq!(String::from_utf8(out).unwrap(), "why\nlabel: ");
        // Not a terminal: refused, the pipe is never read, no prompt shown.
        let mut out = Vec::new();
        let mut input = std::io::Cursor::new(b"t1\n".to_vec());
        let r = terminal_answer("", "label: ", false, &mut input, &mut out);
        assert!(r.unwrap_err().contains("not a terminal"));
        assert_eq!(input.position(), 0);
        assert!(out.is_empty());
    }

    #[test]
    fn mount_target_read_only_mounts_ro() {
        // bd DAS-Backup-Manager-su1b.30: --read-only (backup-verify.sh) is a
        // read-only mount, healthy pair or degraded, so a diagnostic never
        // writes the target or records a degraded period.
        assert_eq!(
            mount_target_opts("nodev,nosuid,rw,noatime", true),
            "nodev,nosuid,noatime,ro"
        );
        assert_eq!(mount_target_opts("", true), "ro");
        assert_eq!(mount_target_opts("ro,noatime", true), "noatime,ro");
        assert!(buttered_dasd::raid_guard::is_read_only(&mount_target_opts(
            "rw", true
        )));
        // The write intent keeps the configured options.
        assert_eq!(mount_target_opts("nodev,rw", false), "nodev,rw");
    }

    /// `mount-target` mounts with the write intent `backup-run.sh` needs unless
    /// `--read-only` says the caller (`backup-verify.sh`) persists nothing from
    /// what it reads (bd DAS-Backup-Manager-su1b.23).
    #[test]
    fn mount_target_read_only_flag_picks_the_read_only_job() {
        use buttered_dasd::raid_guard::{Intent, Job};
        assert_eq!(Job::for_mount_target(false), Job::MountTarget);
        assert_eq!(Job::for_mount_target(false).intent(), Intent::Write);
        assert_eq!(Job::for_mount_target(true), Job::VerifyMount);
        assert_eq!(Job::for_mount_target(true).intent(), Intent::ReadOnly);
    }

    /// A configuration file with one RAID-1 target (a filesystem UUID and two
    /// serials) mounted at `mount`, in `dir`.
    fn mount_target_config(dir: &Path, mount: &str) -> PathBuf {
        let mut config = Config::default();
        let mut target = test_target("pair", "5eed0016-0000-4000-8000-000000000016", mount);
        target.serials = vec!["SERIAL11".into(), "SERIAL12".into()];
        config.targets = vec![target];
        config.das.mount_opts = "nodev,rw,noatime".into();
        let path = dir.join("config.toml");
        std::fs::write(&path, config.to_toml().unwrap()).unwrap();
        path
    }

    /// The hold `backup-run.sh` hands down: a lock file this process holds
    /// open, named by descriptor number.
    fn handed_down_lock(dir: &Path) -> (std::fs::File, CliLock) {
        use std::os::fd::AsRawFd;
        let path = dir.join("maintenance.lock");
        let file = std::fs::File::create(&path).unwrap();
        file.lock().unwrap();
        let lock = CliLock {
            site: maintenance::LockSite {
                path,
                poll: std::time::Duration::from_millis(1),
            },
            delegated: Some(file.as_raw_fd().to_string().into()),
        };
        (file, lock)
    }

    fn refuse_to_mount(
        _: &Config,
        _: &buttered_dasd::config::Target,
        _: &maintenance::MaintenanceHeld,
    ) -> Result<buttered_dasd::raid_guard::Outcome, buttered_dasd::raid_guard::Failure> {
        panic!("the mount ran although the command could not start");
    }

    /// bd DAS-Backup-Manager-su1b.16, 3gzs.11: `mount-target`'s exit status is
    /// what `backup-run.sh` and `backup-verify.sh` act on. Everything that stops
    /// it before the mount is exit 2 with a `CANNOT-RUN` line, and the mount is
    /// never asked for.
    #[test]
    fn mount_target_cannot_run_is_exit_2_with_its_reason_and_mounts_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = mount_target_config(dir.path(), &dir.path().to_string_lossy());
        let (_held, lock) = handed_down_lock(dir.path());
        let none = CliLock {
            site: lock.site.clone(),
            delegated: None,
        };
        let garbage = CliLock {
            site: lock.site.clone(),
            delegated: Some("not-a-number".into()),
        };
        let not_the_lock = CliLock {
            site: lock.site.clone(),
            delegated: Some("999999".into()),
        };
        let run = |label: &str, config: &Path, lock: &CliLock| {
            mount_target_outcome(label, config, false, lock, &refuse_to_mount)
        };

        let (line, code) = run("pair", &dir.path().join("absent.toml"), &lock);
        assert_eq!(code, 2);
        assert!(
            line.starts_with("RAID GUARD: CANNOT-RUN  (cannot read ")
                && line.contains("absent.toml"),
            "{line}"
        );
        assert_eq!(
            run("nobody", &cfg, &lock),
            (
                "RAID GUARD: CANNOT-RUN  (no [[target]] labelled 'nobody')".to_string(),
                2
            )
        );
        let (line, code) = run("pair", &cfg, &none);
        assert_eq!(code, 2);
        assert!(
            line.contains("only under a maintenance lock handed down by DAS_MAINTENANCE_LOCK_FD"),
            "{line}"
        );
        let (line, code) = run("pair", &cfg, &garbage);
        assert_eq!(code, 2);
        assert!(line.contains("is not a descriptor number"), "{line}");
        let (line, code) = run("pair", &cfg, &not_the_lock);
        assert_eq!(code, 2);
        assert!(line.contains("is not an open descriptor"), "{line}");

        // Not a guarded target: one serial.
        let mut one = Config::load(&cfg).unwrap();
        one.targets[0].serials = vec!["SERIAL11".into()];
        let one_path = dir.path().join("one.toml");
        std::fs::write(&one_path, one.to_toml().unwrap()).unwrap();
        let (line, code) = run("pair", &one_path, &lock);
        assert_eq!(code, 2);
        assert!(line.contains("is not a RAID-1 target"), "{line}");

        // A mount point that is not a directory, and one already mounted.
        let gone = mount_target_config(dir.path(), "/nonexistent/das-mount-target-test");
        let (line, code) = run("pair", &gone, &lock);
        assert_eq!(code, 2);
        assert!(
            line.ends_with("/nonexistent/das-mount-target-test is not a directory)"),
            "{line}"
        );
        let mounted = mount_target_config(dir.path(), "/proc");
        let (line, code) = run("pair", &mounted, &lock);
        assert_eq!(code, 2);
        assert!(line.ends_with("/proc is already a mount point)"), "{line}");
    }

    /// Past the checks the guard's own result decides the line and the exit
    /// status (0 mounted, 1 not mounted, 3 refused), and the mount is asked
    /// for with the options `--read-only` leaves.
    #[test]
    fn mount_target_exit_status_is_the_guards_and_the_mount_gets_the_read_only_options() {
        use buttered_dasd::raid_guard::{Failure, Outcome};
        use std::cell::RefCell;
        let dir = tempfile::tempdir().unwrap();
        let mount = dir.path().join("target");
        std::fs::create_dir(&mount).unwrap();
        let cfg = mount_target_config(dir.path(), &mount.to_string_lossy());
        let (_held, lock) = handed_down_lock(dir.path());

        let seen: RefCell<Vec<(String, bool)>> = RefCell::new(Vec::new());
        let answer: RefCell<Option<Result<Outcome, Failure>>> = RefCell::new(None);
        let mounter =
            |c: &Config, _: &buttered_dasd::config::Target, h: &maintenance::MaintenanceHeld| {
                seen.borrow_mut()
                    .push((c.das.mount_opts.clone(), h.is_delegated()));
                answer.borrow_mut().take().unwrap()
            };
        let run = |read_only: bool, result: Result<Outcome, Failure>| {
            *answer.borrow_mut() = Some(result);
            mount_target_outcome("pair", &cfg, read_only, &lock, &mounter)
        };
        let normal = || Outcome::Normal {
            members: Vec::new(),
            waited: std::time::Duration::ZERO,
            owed: None,
            record_problem: None,
            rejoined_now: false,
        };

        let (line, code) = run(false, Ok(normal()));
        assert_eq!(code, 0, "{line}");
        assert!(line.starts_with("RAID GUARD: OK  ("), "{line}");
        let (line, code) = run(false, Err(Failure::MountFailed("no".into())));
        assert_eq!((line.as_str(), code), ("RAID GUARD: NOT-MOUNTED  (no)", 1));
        let (line, code) = run(
            true,
            Err(Failure::Refused {
                why: "split brain".into(),
                left_mounted: false,
            }),
        );
        assert_eq!(
            (line.as_str(), code),
            ("RAID GUARD: REFUSED  (split brain)", 3)
        );

        assert_eq!(
            *seen.borrow(),
            vec![
                ("nodev,rw,noatime".to_string(), true),
                ("nodev,rw,noatime".to_string(), true),
                ("nodev,noatime,ro".to_string(), true),
            ]
        );
    }

    /// The flag is wired: `backup mount-target --label X --read-only` parses.
    #[test]
    fn mount_target_accepts_read_only() {
        use clap::Parser;
        let cli = Cli::try_parse_from([
            "btrdasd",
            "backup",
            "mount-target",
            "--label",
            "x",
            "--read-only",
        ]);
        assert!(cli.is_ok(), "{:?}", cli.err());
    }

    /// Standard clap sanity check: catches conflicting arg definitions,
    /// missing help text, and other structural mistakes in the `Cli` tree
    /// (including the new `Scrub`/`ScrubAction` variants) without needing to
    /// actually invoke the binary.
    #[test]
    fn cli_definition_is_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn backup_run_asks_the_job_for_what_its_flags_say() {
        let full = backup_run_options(true, true, vec!["a".into()], vec!["t1".into(), "t2".into()]);
        assert_eq!(full.mode, Some(BackupMode::Full));
        assert_eq!(full.sources, Some(vec!["a".to_string()]));
        assert_eq!(full.targets, Some(vec!["t1".to_string(), "t2".to_string()]));
        assert!(full.dry_run && full.boot_archive && full.index_after && full.email_report);
        // No flags: incremental, nothing specified, not a dry run.
        let plain = backup_run_options(false, false, vec![], vec![]);
        assert_eq!(plain.mode, Some(BackupMode::Incremental));
        assert_eq!((plain.sources, plain.targets), (None, None));
        assert!(!plain.dry_run);
        assert!(plain.boot_archive && plain.index_after && plain.email_report);
    }

    #[test]
    fn backup_run_exits_with_the_jobs_status_unless_it_is_0() {
        assert_eq!(backup_run_exit(0), None);
        assert_eq!(backup_run_exit(3), Some(3));
        assert_eq!(backup_run_exit(1), Some(1));
    }

    #[test]
    fn backup_run_prints_unknown_counts_as_null_and_unknown_never_as_zero() {
        let result = |created, sent| backup::BackupResult {
            success: false,
            mode: BackupMode::Incremental,
            snapshots_created: created,
            snapshots_sent: sent,
            snapshots_cleaned: 0,
            bytes_sent: Some(0),
            boot: backup::BootStep::NotSelected,
            recovery_os: backup::RecoveryOsStep::NotSelected,
            usb_link: buttered_dasd::run_steps::UsbLinkStep::NotChecked,
            expiry: buttered_dasd::run_steps::ExpiryStep::NotRun,
            static_subvolumes: buttered_dasd::static_send::StaticStep::NotRun,
            indexed: false,
            report_sent: false,
            errors: Vec::new(),
            duration_secs: 7,
            coverage_message: String::new(),
        };
        assert_eq!(
            backup_run_json(&result(None, Some(0))),
            "{\"success\":false,\"snapshots_created\":null,\"snapshots_sent\":0,\"bytes_sent\":0,\"duration_secs\":7}"
        );
        assert_eq!(
            backup_run_line(&result(None, Some(0))),
            "Backup FAILED: snapshots created: unknown, sent: 0, 0 B in 7s"
        );
        // An unmeasured size is null and `unknown`, never 0 (bd DAS-Backup-Manager-3lpr).
        let unmeasured = backup::BackupResult {
            bytes_sent: None,
            ..result(Some(1), Some(1))
        };
        assert!(
            backup_run_json(&unmeasured).contains("\"bytes_sent\":null"),
            "{}",
            backup_run_json(&unmeasured)
        );
        assert_eq!(
            backup_run_line(&unmeasured),
            "Backup FAILED: snapshots created: 1, sent: 1, unknown in 7s"
        );
        // The counter-case: measured counts print as numbers.
        let ok = backup::BackupResult {
            success: true,
            ..result(Some(2), Some(3))
        };
        assert_eq!(
            backup_run_json(&ok),
            "{\"success\":true,\"snapshots_created\":2,\"snapshots_sent\":3,\"bytes_sent\":0,\"duration_secs\":7}"
        );
        assert_eq!(
            backup_run_line(&ok),
            "Backup succeeded: snapshots created: 2, sent: 3, 0 B in 7s"
        );
        // No recovery drive read: the line alone. One read: its verdict after.
        assert_eq!(
            backup_run_text(&ok),
            "Backup succeeded: snapshots created: 2, sent: 3, 0 B in 7s\n"
        );
        let recorded = backup::BackupResult {
            recovery_os: backup::RecoveryOsStep::Ran(Box::new(
                buttered_dasd::recovery_os::Recording {
                    status: buttered_dasd::recovery_os::RecordStatus::Ok,
                    detail: "nothing needs attention".into(),
                    section: String::new(),
                    entries: Vec::new(),
                },
            )),
            ..result(Some(2), Some(3))
        };
        assert_eq!(
            backup_run_text(&recorded),
            "Backup FAILED: snapshots created: 2, sent: 3, 0 B in 7s\n\
             recovery OS OK: nothing needs attention\n"
        );
    }

    /// `backup run --sources/--targets` and what the run is handed (bd
    /// DAS-Backup-Manager-7tx): no flag is "all"; a flag is exactly what it
    /// names; a flag naming nothing real is a label nobody has, never "all".
    /// bd DAS-Backup-Manager-su1b.11: `raid accept` takes the label and
    /// nothing that answers for the operator — there is no `--yes`.
    #[test]
    fn raid_accept_takes_a_label_and_has_no_yes() {
        match Cli::try_parse_from(["btrdasd", "raid", "accept", "primary"])
            .unwrap()
            .command
        {
            Commands::Raid {
                action: RaidAction::Accept { label, .. },
            } => assert_eq!(label, "primary"),
            _ => panic!("not raid accept"),
        }
        for extra in ["--yes", "-y", "--force"] {
            assert!(
                Cli::try_parse_from(["btrdasd", "raid", "accept", "primary", extra]).is_err(),
                "{extra} accepted"
            );
        }
        assert!(Cli::try_parse_from(["btrdasd", "raid", "accept"]).is_err());
    }

    #[test]
    fn backup_run_flags_become_a_selection_and_never_widen_to_all() {
        let selection = |extra: &[&str]| {
            let mut argv = vec!["btrdasd", "backup", "run"];
            argv.extend_from_slice(extra);
            match Cli::try_parse_from(argv).unwrap().command {
                Commands::Backup {
                    action:
                        BackupAction::Run {
                            sources, targets, ..
                        },
                } => (flag_selection(sources), flag_selection(targets)),
                _ => panic!("not backup run"),
            }
        };
        assert_eq!(selection(&[]), (None, None), "no flag: not specified");
        assert_eq!(
            selection(&["--sources", "a,b", "--targets", "t"]),
            (
                Some(vec!["a".to_string(), "b".to_string()]),
                Some(vec!["t".to_string()])
            )
        );
        // An empty value is not "no flag": it is a label that matches nothing.
        let (sources, targets) = selection(&["--sources", "", "--targets", ""]);
        assert_eq!(sources, Some(vec![String::new()]));
        assert_eq!(targets, Some(vec![String::new()]));
    }

    /// `backup record-run` takes both counts, or `--counts-unknown` — never
    /// both, never neither, never a negative number. `--snaps-created -1` was
    /// refused as an unknown option, so a run whose counts were unknown was
    /// not recorded at all (bd DAS-Backup-Manager-6wt).
    #[test]
    fn record_run_takes_bytes_sent_or_bytes_unknown() {
        // An unmeasured size travels as --bytes-unknown and is None, never 0
        // (bd DAS-Backup-Manager-3lpr); a size is required one way or the other.
        use clap::error::ErrorKind;
        let parse = |extra: &[&str]| {
            let mut argv = vec!["btrdasd", "backup", "record-run", "--counts-unknown"];
            argv.extend_from_slice(extra);
            Cli::try_parse_from(argv)
        };
        let bytes = |cli: Cli| match cli.command {
            Commands::Backup {
                action:
                    BackupAction::RecordRun {
                        bytes_sent,
                        bytes_unknown,
                        ..
                    },
            } => (bytes_sent, bytes_unknown),
            _ => panic!("not record-run"),
        };
        let kind = |extra: &[&str]| parse(extra).err().map(|e| e.kind());
        assert_eq!(
            bytes(parse(&["--bytes-sent", "0"]).unwrap()),
            (Some(0), false)
        );
        assert_eq!(bytes(parse(&["--bytes-unknown"]).unwrap()), (None, true));
        assert_eq!(
            kind(&["--bytes-unknown", "--bytes-sent", "1"]),
            Some(ErrorKind::ArgumentConflict)
        );
        assert_eq!(kind(&[]), Some(ErrorKind::MissingRequiredArgument));
    }

    #[test]
    fn record_run_takes_both_counts_or_counts_unknown() {
        use clap::error::ErrorKind;
        let parse = |extra: &[&str]| {
            let mut argv = vec!["btrdasd", "backup", "record-run", "--bytes-sent", "1"];
            argv.extend_from_slice(extra);
            Cli::try_parse_from(argv)
        };
        let counts = |cli: Cli| match cli.command {
            Commands::Backup {
                action:
                    BackupAction::RecordRun {
                        snaps_created,
                        snaps_sent,
                        counts_unknown,
                        ..
                    },
            } => (snaps_created, snaps_sent, counts_unknown),
            _ => panic!("not record-run"),
        };
        let kind = |extra: &[&str]| parse(extra).err().map(|e| e.kind());

        assert_eq!(
            counts(parse(&["--snaps-created", "53", "--snaps-sent", "94"]).unwrap()),
            (Some(53), Some(94), false)
        );
        assert_eq!(
            counts(parse(&["--snaps-created", "0", "--snaps-sent", "0"]).unwrap()),
            (Some(0), Some(0), false),
            "a measured zero is a count"
        );
        assert_eq!(
            counts(parse(&["--counts-unknown"]).unwrap()),
            (None, None, true)
        );
        assert_eq!(
            kind(&["--counts-unknown", "--snaps-created", "1"]),
            Some(ErrorKind::ArgumentConflict)
        );
        assert_eq!(
            kind(&["--counts-unknown", "--snaps-sent", "1"]),
            Some(ErrorKind::ArgumentConflict)
        );
        assert_eq!(kind(&[]), Some(ErrorKind::MissingRequiredArgument));
        assert_eq!(
            kind(&["--snaps-created", "1"]),
            Some(ErrorKind::MissingRequiredArgument)
        );
        assert_eq!(
            kind(&["--snaps-sent", "1"]),
            Some(ErrorKind::MissingRequiredArgument)
        );
        assert!(kind(&["--snaps-created", "-1", "--snaps-sent", "-1"]).is_some());
        assert!(kind(&["--snaps-created=-1", "--snaps-sent=0"]).is_some());
    }

    #[test]
    fn scrub_subcommands_parse() {
        let run = Cli::try_parse_from(["btrdasd", "scrub", "run"]).unwrap();
        assert!(matches!(
            run.command,
            Commands::Scrub {
                action: ScrubAction::Run { .. }
            }
        ));

        let status = Cli::try_parse_from(["btrdasd", "scrub", "status"]).unwrap();
        assert!(matches!(
            status.command,
            Commands::Scrub {
                action: ScrubAction::Status { .. }
            }
        ));

        let cancel = Cli::try_parse_from(["btrdasd", "scrub", "cancel"]).unwrap();
        assert!(matches!(
            cancel.command,
            Commands::Scrub {
                action: ScrubAction::Cancel { .. }
            }
        ));

        // A bare "scrub" with no action must fail, not silently no-op.
        assert!(Cli::try_parse_from(["btrdasd", "scrub"]).is_err());
    }

    // ---- recovery-os hold-disk (bd DAS-Backup-Manager-7wb) ----

    #[test]
    fn recovery_os_hold_disk_parses_and_needs_a_device() {
        let disk = "/dev/disk/by-id/ata-ST2000DM008-2FR102_SERIAL04";
        let cli =
            Cli::try_parse_from(["btrdasd", "recovery-os", "hold-disk", "--device", disk]).unwrap();
        match cli.command {
            Commands::RecoveryOs {
                action: RecoveryOsAction::HoldDisk { device },
            } => assert_eq!(device, PathBuf::from(disk)),
            _ => panic!("parsed as something other than recovery-os hold-disk"),
        }
        assert!(Cli::try_parse_from(["btrdasd", "recovery-os", "hold-disk"]).is_err());
    }

    #[test]
    fn recovery_os_record_takes_labels_and_a_config() {
        let parsed = |args: &[&str]| match Cli::try_parse_from(args).unwrap().command {
            Commands::RecoveryOs {
                action: RecoveryOsAction::Record { config, labels },
            } => (config, labels),
            _ => panic!("parsed as something other than recovery-os record"),
        };
        assert_eq!(
            parsed(&["btrdasd", "recovery-os", "record"]),
            (PathBuf::from(DEFAULT_CONFIG), Vec::<String>::new())
        );
        assert_eq!(
            parsed(&[
                "btrdasd",
                "recovery-os",
                "record",
                "--config",
                "/c.toml",
                "A",
                "B"
            ]),
            (
                PathBuf::from("/c.toml"),
                vec!["A".to_string(), "B".to_string()]
            )
        );
    }

    #[test]
    fn recovery_os_record_prints_the_section_and_its_verdict_or_why_not() {
        use buttered_dasd::recovery_os::{RecordStatus, Recording};
        let recording = Recording {
            status: RecordStatus::Warn,
            detail: "stale — see RECOVERY OS in the report".into(),
            section: "RECOVERY OS\n  A  not mounted\n".into(),
            entries: Vec::new(),
        };
        let ran = |still: Vec<String>| backup::RecordOutcome::Ran {
            recording: recording.clone(),
            not_mounted: vec!["B".into()],
            still_mounted: still,
        };
        assert_eq!(
            record_outcome_text(&ran(Vec::new()), false),
            (
                "RECOVERY OS\n  A  not mounted\nRecovery OS: WARN  (stale — see RECOVERY OS in the report)\n"
                    .to_string(),
                String::new()
            )
        );
        let (out, err) = record_outcome_text(&ran(vec!["/mnt/a".into()]), true);
        let doc: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(doc["status"], "WARN");
        assert_eq!(doc["detail"], "stale — see RECOVERY OS in the report");
        assert_eq!(doc["not_mounted"], serde_json::json!(["B"]));
        assert_eq!(doc["still_mounted"], serde_json::json!(["/mnt/a"]));
        assert_eq!(doc["drives"], serde_json::json!([]));
        assert!(
            err.starts_with("Error: ") && err.contains("/mnt/a"),
            "{err}"
        );
        assert_eq!(
            record_outcome_text(&backup::RecordOutcome::CouldNotStart("x".into()), false),
            (String::new(), "Error: x\n".to_string())
        );
        assert_eq!(
            record_outcome_text(&backup::RecordOutcome::Aborted("y".into()), true),
            (String::new(), "Error: y\n".to_string())
        );
        assert_eq!(
            record_outcome_text(&backup::RecordOutcome::Deferred("held".into()), false),
            (
                String::new(),
                "Deferred — held; nothing was mounted (exit 75)\n".to_string()
            )
        );
    }

    /// An internal helper: documented in the man page, not offered in help.
    #[test]
    fn recovery_os_hold_disk_is_not_offered_in_the_help() {
        let mut cli = Cli::command();
        let help = cli
            .find_subcommand_mut("recovery-os")
            .unwrap()
            .render_help()
            .to_string();
        assert!(
            help.contains("inspect") && help.contains("status"),
            "{help}"
        );
        assert!(!help.contains("hold-disk"), "{help}");
    }

    #[test]
    fn recovery_os_hold_disk_refuses_json_and_anything_but_a_disk() {
        assert!(hold_disk_json_refusal(true).is_some());
        assert_eq!(hold_disk_json_refusal(false), None);
        // In a thread of its own: a hold blocks the termination signals in
        // the calling thread.
        std::thread::spawn(|| {
            let dir = tempfile::tempdir().unwrap();
            let device = dir.path().join("disk.img");
            std::fs::write(&device, b"x").unwrap();
            let hold = |json| {
                run_recovery_os(
                    RecoveryOsAction::HoldDisk {
                        device: device.clone(),
                    },
                    json,
                )
            };
            assert_eq!(hold(true), 2);
            assert_eq!(hold(false), 2);
        })
        .join()
        .unwrap();
    }

    fn set_env(key: &str, value: &std::path::Path) {
        // SAFETY: callers hold `ENV_LOCK` for the duration of the mutation
        // and any code that reads the var, so no other thread observes a
        // torn value.
        unsafe { std::env::set_var(key, value) };
    }

    fn clear_env(key: &str) {
        // SAFETY: see `set_env`.
        unsafe { std::env::remove_var(key) };
    }

    fn test_target(label: &str, mount_uuid: &str, mount: &str) -> Target {
        Target {
            label: label.to_string(),
            serial: String::new(),
            serials: Vec::new(),
            mount_uuid: Some(mount_uuid.to_string()),
            mount: mount.to_string(),
            role: TargetRole::Primary,
            retention: Retention::default(),
            display_name: label.to_string(),
            esp_partuuid: None,
        }
    }

    fn test_config(labels_and_uuids: &[(&str, &str)]) -> Config {
        let mut config = Config::default();
        config.scrub.targets = labels_and_uuids
            .iter()
            .map(|(l, _)| l.to_string())
            .collect();
        config.targets = labels_and_uuids
            .iter()
            .map(|(label, uuid)| test_target(label, uuid, &format!("/mnt/{label}")))
            .collect();
        config
    }

    /// A target with no scrub-state entry and no btrfs record at all must
    /// report "never scrubbed" — not an error, not a crash. This is the
    /// exact shape `system-recovery-B-2tb` was in before its first scrub
    /// (bd DAS-Backup-Manager-0kn acceptance criterion).
    /// `scrub status --json` must stay JSON whatever a label, an outcome or an
    /// error text holds: a newline or a tab went out raw (bd 4kd).
    #[test]
    fn scrub_target_json_escapes_control_characters() {
        let mut v = ScrubTargetView::new("line one\nline two\\back\tslash \"q\"");
        v.fsuuid = Some("uuid\u{1}x".into());
        v.outcome = Some("finished\r\n".into());
        v.resolve_error = Some("no such\u{7f} target\n".into());
        let json = scrub_target_json(&v);
        let parsed: serde_json::Value =
            serde_json::from_str(&json).unwrap_or_else(|e| panic!("not JSON ({e}): {json}"));
        assert_eq!(parsed["label"], "line one\nline two\\back\tslash \"q\"");
        assert_eq!(parsed["fsuuid"], "uuid\u{1}x");
        assert_eq!(parsed["outcome"], "finished\r\n");
        assert_eq!(parsed["resolve_error"], "no such\u{7f} target\n");
        assert_eq!(parsed["ok"], serde_json::Value::Null);
    }

    #[test]
    fn never_scrubbed_target_is_graceful() {
        let _guard = ENV_LOCK.lock().unwrap();
        let tmp =
            std::env::temp_dir().join(format!("btrdasd-scrub-test-never-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let state_path = tmp.join("scrub-state.json");
        let btrfs_dir = tmp.join("btrfs-status");
        std::fs::create_dir_all(&btrfs_dir).unwrap();

        set_env("DAS_SCRUB_STATE", &state_path);
        set_env("DAS_BTRFS_STATUS_DIR", &btrfs_dir);

        let config = test_config(&[("never-target", "11111111-1111-1111-1111-111111111111")]);
        let (views, warning) = gather_scrub_status(&config);

        clear_env("DAS_SCRUB_STATE");
        clear_env("DAS_BTRFS_STATUS_DIR");
        let _ = std::fs::remove_dir_all(&tmp);

        assert!(warning.is_none(), "a missing state file is not an error");
        assert_eq!(views.len(), 1);
        let v = &views[0];
        assert_eq!(v.source, "never");
        assert_eq!(v.status_word(), "NEVER SCRUBBED");
        assert_eq!(
            v.fsuuid.as_deref(),
            Some("11111111-1111-1111-1111-111111111111")
        );
        assert!(v.last_success_epoch.is_none());
        assert!(v.bytes_scrubbed.is_none());

        // Must also render and JSON-encode without panicking.
        let table = format_scrub_status(&views, &config);
        assert!(table.contains("NEVER SCRUBBED"));
        let json = scrub_target_json(v);
        assert!(json.contains("\"status\":\"NEVER SCRUBBED\""));
        assert!(json.contains("\"last_success_epoch\":null"));
    }

    /// bd DAS-Backup-Manager-weo: a pass that was killed leaves its `running`
    /// record, and status must say INTERRUPTED, not show the earlier finished
    /// pass as if it were current. A pass that is running now says RUNNING.
    #[test]
    fn status_reads_an_unfinished_running_record_as_interrupted() {
        let uuid = "33333333-3333-3333-3333-333333333333";
        let config = test_config(&[("killed-target", uuid)]);
        let mut state = scrub::ScrubState::default();
        let attempt = |pid, boot_id| scrub::AttemptState {
            outcome: "running".into(),
            started_epoch: 1_785_000_000,
            pid,
            boot_id,
            ..Default::default()
        };
        let entry = |attempt| scrub::FsState {
            target_label: "killed-target".into(),
            mountpoint: "/mnt/killed-target".into(),
            last_success_epoch: Some(1_784_000_000),
            last_attempt: attempt,
        };

        state
            .filesystems
            .insert(uuid.into(), entry(attempt(None, None)));
        let v = build_scrub_target_view(&config, "killed-target", Some(&state));
        assert_eq!(v.status_word(), "INTERRUPTED");
        assert_eq!(v.outcome.as_deref(), Some("interrupted"));
        assert_eq!(v.last_success_epoch, Some(1_784_000_000));
        let table = format_scrub_status(&[v], &config);
        assert!(table.contains("INTERRUPTED"), "{table}");
        assert!(table.contains("outcome=interrupted"), "{table}");

        state.filesystems.insert(
            uuid.into(),
            entry(attempt(Some(std::process::id()), scrub::current_boot_id())),
        );
        let v = build_scrub_target_view(&config, "killed-target", Some(&state));
        assert_eq!(v.status_word(), "RUNNING");
        assert_eq!(v.outcome.as_deref(), Some("running"));
    }

    /// bd DAS-Backup-Manager-su1b.15: a scrub paused by hand says PAUSED with
    /// since/by, and is not counted as a failure. Its figures are what the
    /// stopped scrub had measured, `unknown` when unread (bd su1b.28).
    #[test]
    fn status_reads_a_paused_record_as_paused() {
        let uuid = "55555555-5555-5555-5555-555555555555";
        let config = test_config(&[("paused-target", uuid)]);
        let mut state = scrub::ScrubState::default();
        state.filesystems.insert(
            uuid.into(),
            scrub::FsState {
                target_label: "paused-target".into(),
                mountpoint: "/mnt/paused-target".into(),
                last_success_epoch: Some(1_784_000_000),
                last_attempt: scrub::AttemptState {
                    outcome: "paused".into(),
                    started_epoch: 1_785_000_000,
                    yielded_to: Some("btrdasd scrub pause pid 9".into()),
                    yielded_epoch: Some(1_785_003_600),
                    yields: Some(1),
                    ..Default::default()
                },
            },
        );
        let v = build_scrub_target_view(&config, "paused-target", Some(&state));
        assert_eq!(v.status_word(), "PAUSED");
        assert_eq!(v.ok, None, "a pause is neither a pass nor a failure");
        let detail = v.detail.clone().unwrap_or_default();
        assert!(detail.contains("by btrdasd scrub pause pid 9"), "{detail}");
        assert!(detail.contains("since "), "{detail}");

        let attempt = &mut state.filesystems.get_mut(uuid).unwrap().last_attempt;
        attempt.bytes_scrubbed = 4096;
        attempt.duration_secs = 13;
        let v = build_scrub_target_view(&config, "paused-target", Some(&state));
        assert_eq!((v.bytes_scrubbed, v.duration_secs), (Some(4096), Some(13)));
        assert_eq!(v.finished_epoch, None, "a paused scrub has not finished");

        let attempt = &mut state.filesystems.get_mut(uuid).unwrap().last_attempt;
        attempt.counters_unknown = true;
        let v = build_scrub_target_view(&config, "paused-target", Some(&state));
        assert_eq!(v.bytes_scrubbed, None);
        assert!(v.figures_unknown);
    }

    /// bd DAS-Backup-Manager-su1b.2 (step A3): a pass paused for a backup
    /// says YIELDED, names whom it yielded to and when, and shows none of
    /// the earlier pass's figures as its own. One whose process died while
    /// paused says INTERRUPTED.
    #[test]
    fn status_reads_a_yielded_record_as_yielded_or_interrupted() {
        let uuid = "44444444-4444-4444-4444-444444444444";
        let config = test_config(&[("paused-target", uuid)]);
        let mut state = scrub::ScrubState::default();
        let attempt = |pid, boot_id, yielded_epoch| scrub::AttemptState {
            outcome: "yielded".into(),
            started_epoch: 1_785_000_000,
            finished_epoch: 0,
            pid,
            boot_id,
            yielded_to: Some("backup-run.sh pid 4242".into()),
            yielded_epoch,
            yields: Some(1),
            paused_secs: Some(0),
            ..Default::default()
        };
        let entry = |attempt| scrub::FsState {
            target_label: "paused-target".into(),
            mountpoint: "/mnt/paused-target".into(),
            last_success_epoch: Some(1_784_000_000),
            last_attempt: attempt,
        };
        let table = |v: &ScrubTargetView| format_scrub_status(std::slice::from_ref(v), &config);

        state.filesystems.insert(
            uuid.into(),
            entry(attempt(
                Some(std::process::id()),
                scrub::current_boot_id(),
                Some(1_785_003_600),
            )),
        );
        let v = build_scrub_target_view(&config, "paused-target", Some(&state));
        assert_eq!(v.status_word(), "YIELDED");
        assert_eq!(v.outcome.as_deref(), Some("yielded"));
        assert_eq!(v.ok, None, "no result yet");
        assert_eq!(v.finished_epoch, None);
        assert_eq!(v.bytes_scrubbed, None);
        assert_eq!(v.last_success_epoch, Some(1_784_000_000));
        let hhmm =
            buttered_dasd::caldate::local_datetime(1_785_003_600).unwrap()[11..16].to_string();
        let shown = table(&v);
        assert!(
            shown.contains(&format!(
                "yielded to backup-run.sh pid 4242 at {hhmm}, resumes when it finishes"
            )),
            "{shown}"
        );
        assert!(scrub_target_json(&v).contains("\"status\":\"YIELDED\""));

        // No time recorded: say nothing about when, never a time from 0.
        state.filesystems.insert(
            uuid.into(),
            entry(attempt(
                Some(std::process::id()),
                scrub::current_boot_id(),
                None,
            )),
        );
        let v = build_scrub_target_view(&config, "paused-target", Some(&state));
        let shown = table(&v);
        assert!(
            shown.contains("(yielded to backup-run.sh pid 4242, resumes when it finishes)"),
            "{shown}"
        );

        state
            .filesystems
            .insert(uuid.into(), entry(attempt(None, None, Some(1_785_003_600))));
        let v = build_scrub_target_view(&config, "paused-target", Some(&state));
        assert_eq!(v.status_word(), "INTERRUPTED");
        assert_eq!(v.outcome.as_deref(), Some("interrupted"));
        assert_eq!(v.ok, Some(false));
        assert_eq!(v.finished_epoch, None);
    }

    /// An interrupted attempt whose figures were never read prints `unknown`
    /// (bytes and errors), never `0 B` or `errors=no errors`; one whose
    /// counters were read prints them (bd DAS-Backup-Manager-su1b.22).
    #[test]
    fn status_prints_unknown_for_unread_figures_and_the_counts_when_read() {
        let uuid = "44444444-4444-4444-4444-444444444444";
        let config = test_config(&[("hurt-target", uuid)]);
        let mut state = scrub::ScrubState::default();
        let mut attempt = scrub::AttemptState {
            outcome: "interrupted".into(),
            ok: false,
            finished_epoch: 1_785_000_100,
            counters_unknown: true,
            ..Default::default()
        };
        let entry = |attempt| scrub::FsState {
            target_label: "hurt-target".into(),
            mountpoint: "/mnt/hurt-target".into(),
            last_success_epoch: None,
            last_attempt: attempt,
        };
        state
            .filesystems
            .insert(uuid.into(), entry(attempt.clone()));
        let v = build_scrub_target_view(&config, "hurt-target", Some(&state));
        let shown = format_scrub_status(&[v], &config);
        assert!(shown.contains("errors=unknown"), "{shown}");
        assert!(!shown.contains("no errors"), "{shown}");
        assert!(shown.contains("unknown"), "{shown}");

        attempt.counters_unknown = false;
        attempt.counters.corrected_errors = 7;
        attempt.error_total = 7;
        state.filesystems.insert(uuid.into(), entry(attempt));
        let v = build_scrub_target_view(&config, "hurt-target", Some(&state));
        let shown = format_scrub_status(&[v], &config);
        assert!(shown.contains("errors=corrected=7"), "{shown}");
    }

    /// bd 3gzs.12: `scrub status` opens with a header, sets a filesystem that
    /// failed or needs a look apart (status word first, reason kept), keeps the
    /// table as it was and closes with one RESULT row per filesystem.
    #[test]
    fn status_sets_the_failed_apart_and_closes_with_a_row_per_filesystem() {
        let (good, bad, never) = (
            "66666666-6666-6666-6666-666666666666",
            "77777777-7777-7777-7777-777777777777",
            "88888888-8888-8888-8888-888888888888",
        );
        let config = test_config(&[
            ("good-target", good),
            ("bad-target", bad),
            ("new-target", never),
        ]);
        let mut state = scrub::ScrubState::default();
        let mut put = |uuid: &str, label: &str, ok: bool| {
            state.filesystems.insert(
                uuid.into(),
                scrub::FsState {
                    target_label: label.into(),
                    mountpoint: format!("/mnt/{label}"),
                    last_success_epoch: ok.then_some(1_785_000_000),
                    last_attempt: scrub::AttemptState {
                        outcome: "finished".into(),
                        ok,
                        finished_epoch: 1_785_000_100,
                        bytes_scrubbed: 4096,
                        ..Default::default()
                    },
                },
            );
        };
        put(good, "good-target", true);
        put(bad, "bad-target", false);
        let views: Vec<_> = ["good-target", "bad-target", "new-target"]
            .iter()
            .map(|l| build_scrub_target_view(&config, l, Some(&state)))
            .collect();

        let shown = format_scrub_status(&views, &config);

        let first = shown.lines().next().unwrap();
        assert!(
            first.starts_with("━━ btrdasd scrub status — ") && first.ends_with(" ━━"),
            "{shown}"
        );
        assert!(
            shown.contains("\n── NEEDS ATTENTION ──\n  FAIL    bad-target "),
            "{shown}"
        );
        assert!(shown.contains("\n  WARN    new-target "), "{shown}");
        let attention = shown.split("── NEEDS ATTENTION ──\n").nth(1).unwrap();
        assert!(
            !attention
                .split("\n\n")
                .next()
                .unwrap()
                .contains("good-target"),
            "{shown}"
        );
        // The table is as it was.
        assert!(
            shown.contains("Target                   Status             Age"),
            "{shown}"
        );
        assert!(
            shown.contains(
                "    uuid=66666666-6666-6666-6666-666666666666 source=state outcome=finished"
            ),
            "{shown}"
        );
        // One RESULT row per filesystem, in config order.
        let result = shown.split("\nRESULT\n").nth(1).expect("a RESULT block");
        let rows: Vec<&str> = result.lines().skip(1).filter(|l| !l.is_empty()).collect();
        assert_eq!(rows.len(), 3, "{result}");
        assert!(rows[0].starts_with("  OK    good-target"), "{result}");
        assert!(rows[1].starts_with("  FAIL  bad-target"), "{result}");
        assert!(rows[2].starts_with("  WARN  new-target"), "{result}");
    }

    /// Nothing to look at: no attention block, the RESULT block still there.
    #[test]
    fn status_of_clean_filesystems_has_no_attention_block() {
        let uuid = "99999999-9999-9999-9999-999999999999";
        let config = test_config(&[("clean-target", uuid)]);
        let mut state = scrub::ScrubState::default();
        state.filesystems.insert(
            uuid.into(),
            scrub::FsState {
                target_label: "clean-target".into(),
                mountpoint: "/mnt/clean-target".into(),
                last_success_epoch: Some(1_785_000_000),
                last_attempt: scrub::AttemptState {
                    outcome: "finished".into(),
                    ok: true,
                    finished_epoch: 1_785_000_100,
                    bytes_scrubbed: 4096,
                    ..Default::default()
                },
            },
        );
        let v = build_scrub_target_view(&config, "clean-target", Some(&state));
        let shown = format_scrub_status(&[v], &config);
        assert!(!shown.contains("NEEDS ATTENTION"), "{shown}");
        assert!(shown.contains("\nRESULT\n"), "{shown}");
    }

    /// bd su1b.35: an interrupted attempt whose duration was never read says
    /// `unknown` in the table and `null` in JSON, not `0m 0s`.
    #[test]
    fn status_says_unknown_for_a_duration_never_read() {
        let uuid = "99999999-9999-9999-9999-999999999999";
        let config = test_config(&[("cut-target", uuid)]);
        let mut state = scrub::ScrubState::default();
        state.filesystems.insert(
            uuid.into(),
            scrub::FsState {
                target_label: "cut-target".into(),
                mountpoint: "/mnt/cut-target".into(),
                last_success_epoch: None,
                last_attempt: scrub::AttemptState {
                    outcome: "interrupted".into(),
                    finished_epoch: 1_785_000_100,
                    counters_unknown: true,
                    ..Default::default()
                },
            },
        );
        let v = build_scrub_target_view(&config, "cut-target", Some(&state));
        assert_eq!(v.duration_secs, None);
        assert!(scrub_target_json(&v).contains("\"duration_secs\":null"));
        let shown = format_scrub_status(&[v], &config);
        assert!(!shown.contains("0m 0s"), "{shown}");
        let row = shown
            .lines()
            .find(|l| l.starts_with("cut-target "))
            .expect("a table row");
        assert!(row.trim_end().ends_with(scrub::UNKNOWN), "{shown}");
    }

    /// bd 3gzs.11: bytes scrubbed are shown when measured and withheld when the
    /// attempt's figures are unknown.
    #[test]
    fn the_view_keeps_measured_bytes_and_withholds_unknown_ones() {
        let uuid = "55555555-5555-5555-5555-555555555555";
        let config = test_config(&[("bytes-target", uuid)]);
        let view_of = |unknown: bool| {
            let mut state = scrub::ScrubState::default();
            state.filesystems.insert(
                uuid.into(),
                scrub::FsState {
                    target_label: "bytes-target".into(),
                    mountpoint: "/mnt/bytes-target".into(),
                    last_success_epoch: None,
                    last_attempt: scrub::AttemptState {
                        outcome: "finished".into(),
                        ok: true,
                        bytes_scrubbed: 4096,
                        counters_unknown: unknown,
                        ..Default::default()
                    },
                },
            );
            build_scrub_target_view(&config, "bytes-target", Some(&state))
        };
        assert_eq!(view_of(false).bytes_scrubbed, Some(4096));
        assert_eq!(view_of(true).bytes_scrubbed, None);
        // bd su1b.28: the JSON says why the bytes are null.
        for unknown in [false, true] {
            let json: serde_json::Value =
                serde_json::from_str(&scrub_target_json(&view_of(unknown))).unwrap();
            assert_eq!(json["figures_unknown"], unknown);
        }
    }

    /// bd DAS-Backup-Manager-nsvh: a success filed for a scrub that read
    /// nothing is UNPROVEN in `scrub status`, with no age taken from it.
    #[test]
    fn a_filed_success_with_nothing_scrubbed_is_unproven() {
        let uuid = "66666666-6666-6666-6666-666666666666";
        let config = test_config(&[("empty-read", uuid)]);
        let mut state = scrub::ScrubState::default();
        state.filesystems.insert(
            uuid.into(),
            scrub::FsState {
                target_label: "empty-read".into(),
                mountpoint: "/mnt/empty-read".into(),
                last_success_epoch: Some(900_000),
                last_attempt: scrub::AttemptState {
                    outcome: "finished".into(),
                    ok: true,
                    finished_epoch: 900_000,
                    ..Default::default()
                },
            },
        );
        let v = build_scrub_target_view(&config, "empty-read", Some(&state));
        assert_eq!(v.status_word(), "UNPROVEN");
        assert_eq!((v.ok, v.last_success_epoch), (None, None));
        assert_eq!(scrub_status_class(v.status_word()), "WARN");
    }

    /// A pass the signal stopped is INTERRUPTED in the table whatever its `ok`.
    #[test]
    fn status_word_names_a_caught_signal_interrupted() {
        let mut v = ScrubTargetView::new("t");
        v.source = "state";
        v.outcome = Some("interrupted".into());
        v.ok = Some(false);
        assert_eq!(v.status_word(), "INTERRUPTED");
    }

    /// A target with a raw btrfs record but no entry in the engine's own
    /// state file (the real shape of all three DAS filesystems today — see
    /// bd DAS-Backup-Manager-0kn) must be reported from that record, not
    /// treated as "never scrubbed".
    #[test]
    fn btrfs_record_fallback_when_state_has_no_entry() {
        let _guard = ENV_LOCK.lock().unwrap();
        let tmp = std::env::temp_dir().join(format!(
            "btrdasd-scrub-test-fallback-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        let state_path = tmp.join("scrub-state.json");
        let btrfs_dir = tmp.join("btrfs-status");
        std::fs::create_dir_all(&btrfs_dir).unwrap();

        let fsuuid = "22222222-2222-2222-2222-222222222222";
        let record = format!(
            "scrub status:1\n{fsuuid}:1|data_extents_scrubbed:10|tree_extents_scrubbed:1|\
data_bytes_scrubbed:1048576|tree_bytes_scrubbed:4096|read_errors:0|csum_errors:0|\
verify_errors:0|no_csum:0|csum_discards:0|super_errors:0|malloc_errors:0|\
uncorrectable_errors:0|corrected_errors:0|last_physical:1048576|t_start:1785000000|\
t_resumed:0|duration:120|canceled:0|finished:1\n"
        );
        std::fs::write(btrfs_dir.join(format!("scrub.status.{fsuuid}")), record).unwrap();

        set_env("DAS_SCRUB_STATE", &state_path);
        set_env("DAS_BTRFS_STATUS_DIR", &btrfs_dir);

        let config = test_config(&[("fallback-target", fsuuid)]);
        let (views, warning) = gather_scrub_status(&config);

        clear_env("DAS_SCRUB_STATE");
        clear_env("DAS_BTRFS_STATUS_DIR");
        let _ = std::fs::remove_dir_all(&tmp);

        assert!(warning.is_none());
        assert_eq!(views.len(), 1);
        let v = &views[0];
        assert_eq!(v.source, "btrfs");
        assert_eq!(v.status_word(), "OK");
        assert_eq!(v.outcome.as_deref(), Some("finished"));
        assert_eq!(v.ok, Some(true));
        assert_eq!(v.last_success_epoch, Some(1785000000 + 120));
        assert_eq!(v.bytes_scrubbed, Some(1048576 + 4096));
    }

    /// An unresolvable target (no matching `[[target]]`, no serial, no
    /// `mount_uuid`) must surface a clear resolve error, never panic.
    #[test]
    fn unresolvable_target_reports_error_not_panic() {
        let mut config = Config::default();
        config.scrub.targets = vec!["ghost-target".to_string()];
        // Deliberately no matching [[target]] entry.
        config.targets = Vec::new();

        let (views, _warning) = gather_scrub_status(&config);
        assert_eq!(views.len(), 1);
        let v = &views[0];
        assert_eq!(v.source, "unresolved");
        assert_eq!(v.status_word(), "UNRESOLVED");
        assert!(v.resolve_error.is_some());
        assert!(v.fsuuid.is_none());

        let table = format_scrub_status(&views, &config);
        assert!(table.contains("UNRESOLVED"));
        let json = scrub_target_json(v);
        assert!(json.contains("\"fsuuid\":null"));
    }

    /// The critical negative-path proof (`bd DAS-Backup-Manager-0kn`
    /// review, 2026-08-01): idle DAS targets — the real, everyday state
    /// between backups — have configured mount points that are bare,
    /// unmounted directories. `find_actively_scrubbing_target` must never
    /// mistake that for "this filesystem is scrubbing", no matter what is
    /// actually mounted underneath that bare path. `test_target()` sets
    /// `mount = "/mnt/<label>"`, which does not exist as a mountpoint on a
    /// dev box — exactly the idle-target shape.
    #[test]
    fn find_actively_scrubbing_target_skips_unmounted_targets() {
        let config = test_config(&[
            ("bogus-a", "11111111-1111-1111-1111-111111111111"),
            ("bogus-b", "22222222-2222-2222-2222-222222222222"),
        ]);
        assert!(
            find_actively_scrubbing_target(&config).is_none(),
            "an unmounted target's bare directory must never read as an active scrub"
        );
    }

    /// The sharper half of the same proof: point a target's mount at a
    /// path that IS a real, live mountpoint ("/") but tag it with a UUID
    /// that can never match. This is exactly the exploit the reviewer
    /// demonstrated — a bare DAS mount point falling through to a live
    /// filesystem that happens to be mid-scrub for unrelated reasons (a
    /// scheduled `btrfs-scrub@` unit) must still be skipped, proving the
    /// guard is genuinely UUID-driven and not merely "path doesn't exist".
    #[test]
    fn find_actively_scrubbing_target_skips_real_mount_with_mismatched_uuid() {
        let mut config = test_config(&[("root-mismatch", "00000000-0000-0000-0000-000000000000")]);
        config.targets[0].mount = "/".to_string();
        assert!(
            find_actively_scrubbing_target(&config).is_none(),
            "a real mount backed by the WRONG filesystem must never be trusted"
        );
    }

    /// `cancel_running_scrub` probes the real, host-wide
    /// `/run/das-scrub.lock` (it is not overridable — the engine's own
    /// tests take the same real path, single-threaded, for the same
    /// reason: cancel semantics must exercise the actual production lock).
    /// This test therefore cannot assume a particular host state — it may
    /// run unprivileged (EACCES opening the lock), as root with no DAS
    /// scrub running (the ordinary "nothing to cancel" case), or, in
    /// principle, while a real scrub happens to be in progress. What it
    /// asserts is only that every one of those paths returns cleanly
    /// (no panic) with a non-empty, recognizable message — never silence,
    /// never a crash.
    #[test]
    fn cancel_running_scrub_never_panics() {
        let config = test_config(&[]);
        match cancel_running_scrub(&config) {
            Ok(msg) => assert!(
                msg.contains("nothing to cancel")
                    || msg.contains("No scrub pass")
                    || msg.contains("lock held"),
                "unexpected message: {msg}"
            ),
            Err(e) => {
                // Only acceptable failure is a permissions error opening the
                // real /run/das-scrub.lock path when not running as root.
                assert!(
                    e.contains("this command must run as root")
                        || e.contains("could not check scrub lock"),
                    "unexpected error: {e}"
                );
            }
        }
    }

    /// su1b.2 A4 fix round: `btrdasd setup` holds the scrub singleton while it
    /// writes, recorded as such. `scrub cancel` must not read that as a live
    /// pass: it refuses, naming setup, and cancels nothing. A real pass's hold
    /// is still a pass.
    #[test]
    fn cancel_refuses_while_setup_holds_the_scrub_singleton() {
        let config = test_config(&[]);
        let dir = tempfile::tempdir().unwrap();
        let lock = dir.path().join("das-scrub.lock");

        let setup =
            buttered_dasd::backup::SingletonHeld::try_acquire_at(&lock, "btrdasd setup --upgrade")
                .unwrap()
                .unwrap();
        let refused = cancel_running_scrub_at(&lock, &config);
        drop(setup);
        let error = refused.expect_err("setup's hold is not a pass to cancel");
        assert!(
            error.contains(&format!(
                "btrdasd setup --upgrade pid {}",
                std::process::id()
            )),
            "{error}"
        );
        assert!(error.contains("not a scrub pass"), "{error}");

        let pass = buttered_dasd::backup::SingletonHeld::try_acquire_at(&lock, "btrdasd scrub run")
            .unwrap()
            .unwrap();
        let met = cancel_running_scrub_at(&lock, &config);
        drop(pass);
        assert!(
            met.as_ref().is_ok_and(|m| m.contains("lock held")),
            "a real pass is still a pass: {met:?}"
        );
        assert!(
            met.as_ref()
                .is_ok_and(|m| m.contains("yielded to a backup")),
            "the no-active-scrub answer names a yielded pass: {met:?}"
        );

        assert_eq!(
            cancel_running_scrub_at(&lock, &config).unwrap(),
            "No scrub pass is currently running — nothing to cancel."
        );
    }

    #[test]
    fn format_duration_secs_formats_hours_and_minutes() {
        assert_eq!(format_duration_secs(59), "0m 59s");
        assert_eq!(format_duration_secs(60), "1m 0s");
        assert_eq!(format_duration_secs(3661), "1h 1m");
        assert_eq!(format_duration_secs(6274), "1h 44m");
    }

    // --- exit_code_for_pass (bd DAS-Backup-Manager-18p) --------------------
    //
    // "Setup failure -> nonzero" (config load errors, lock IO errors,
    // ScrubError::NoTargets) is deliberately NOT tested here: those never
    // produce a `ScrubPass` value at all, so `exit_code_for_pass` is never
    // called for them — they already exit nonzero via `?` propagation out
    // of `scrub::run_scrub_pass` in `main()`. This was exercised live
    // during the original `scrub run` wiring verification (a config with
    // `[scrub].targets = []` correctly produced `Error: NoTargets` and
    // process exit 1, and a disabled/unresolvable-target config correctly
    // propagated a nonzero exit through the same path) — see this task's
    // report file for the transcript.

    /// `scrub_launched` mirrors the real engine invariant: it is only ever
    /// `true` once `Command::spawn()` for `btrfs scrub start` has been
    /// confirmed to succeed, and `started_epoch` is stamped in the same
    /// branch — see `scrub::ScrubFsResult::scrub_launched`.
    fn fake_result(scrub_launched: bool) -> scrub::ScrubFsResult {
        scrub::ScrubFsResult {
            target_label: "t".to_string(),
            fsuuid: "11111111-1111-1111-1111-111111111111".to_string(),
            mountpoint: "/mnt/t".to_string(),
            outcome: None,
            counters: scrub::ScrubCounters::default(),
            bytes_scrubbed: 0,
            started_epoch: if scrub_launched { 1_700_000_100 } else { 0 },
            finished_epoch: 0,
            duration_secs: 0,
            errors: Vec::new(),
            mounted_by_engine: false,
            scrub_launched,
            interrupted_by: None,
            yields: Vec::new(),
            pending_yield: None,
            paused: None,
            stopped: Vec::new(),
            interruption_record_read: false,
            late: false,
        }
    }

    fn fake_pass(
        status: scrub::PassStatus,
        results: Vec<scrub::ScrubFsResult>,
    ) -> scrub::ScrubPass {
        scrub::ScrubPass {
            status,
            started_epoch: 1_700_000_000,
            finished_epoch: 1_700_003_600,
            results,
            errors: Vec::new(),
            already_scrubbed: Vec::new(),
        }
    }

    #[test]
    fn exit_code_for_pass_all_clean_is_zero() {
        let mut result = fake_result(true);
        result.outcome = Some(scrub::ScrubOutcome::Finished);
        let pass = fake_pass(scrub::PassStatus::Completed, vec![result]);
        assert_eq!(exit_code_for_pass(&pass), 0);
    }

    #[test]
    fn exit_code_for_pass_ran_with_errors_is_zero() {
        // Scrubbing was attempted and completed, but found real damage
        // (nonzero error counters). The whole point of bd 18p: this must
        // NOT fail the process exit code, or Sentinel would retry-loop a
        // multi-hour pass on hardware that is genuinely failing.
        let mut result = fake_result(true);
        result.outcome = Some(scrub::ScrubOutcome::Finished);
        result.counters.csum_errors = 3;
        result.errors.push("errors found: csum=3".to_string());
        let pass = fake_pass(scrub::PassStatus::Completed, vec![result]);
        assert_eq!(
            exit_code_for_pass(&pass),
            0,
            "per-FS damage must not fail the process exit code"
        );
    }

    #[test]
    fn exit_code_for_pass_aborted_mid_pass_is_zero() {
        // A scrub that launched (scrub_launched set) but died mid-run
        // (Aborted) still counts as "ran" for exit-code purposes.
        let mut result = fake_result(true);
        result.outcome = Some(scrub::ScrubOutcome::Aborted);
        result
            .errors
            .push("scrub aborted (did not complete)".to_string());
        let pass = fake_pass(scrub::PassStatus::Completed, vec![result]);
        assert_eq!(exit_code_for_pass(&pass), 0);
    }

    #[test]
    fn exit_code_for_pass_nothing_resolvable_is_nonzero() {
        // Every target failed before any scrub was ever attempted --
        // scrub_launched stays false because resolve_target_fsuuid/
        // ensure_mounted never succeeded for anything. This is the one case
        // that must be treated as "could not run".
        let mut a = fake_result(false);
        a.errors
            .push("no [[target]] with label 'a' in config".to_string());
        let mut b = fake_result(false);
        b.errors
            .push("cannot mount /mnt/b: exit status 32".to_string());
        let pass = fake_pass(scrub::PassStatus::Completed, vec![a, b]);
        assert_eq!(exit_code_for_pass(&pass), 1);
    }

    /// The exact regression this task's review caught: `Command::spawn()`
    /// for `btrfs scrub start` failing on every target (binary missing,
    /// broken `PATH`, exec format error) is a fast, systemic setup failure —
    /// no scrub was ever issued anywhere. Constructed the way the OLD buggy
    /// code would have produced it (`started_epoch` stamped as if a scrub
    /// began, because that used to happen *before* `spawn()` was even
    /// attempted) to prove `exit_code_for_pass` now ignores `started_epoch`
    /// entirely and keys only on `scrub_launched`.
    #[test]
    fn exit_code_for_pass_spawn_failure_on_all_targets_is_nonzero() {
        let mut spawn_failed = fake_result(false);
        // What the pre-fix bug would have left behind: a non-zero
        // started_epoch despite the child process never launching.
        spawn_failed.started_epoch = 1_700_000_100;
        spawn_failed
            .errors
            .push("cannot start btrfs scrub on /mnt/a: No such file or directory".to_string());
        let pass = fake_pass(scrub::PassStatus::Completed, vec![spawn_failed]);
        assert_eq!(
            exit_code_for_pass(&pass),
            1,
            "a spawn failure on every target must exit nonzero even if started_epoch is \
             (wrongly) non-zero — scrub_launched is the authoritative signal"
        );
    }

    #[test]
    fn exit_code_for_pass_partially_resolvable_is_zero() {
        // The explicit judgment call from the brief: some targets scrubbed,
        // some could not be mounted. Recommendation taken: still 0, since
        // scrubbing genuinely occurred and the skips are surfaced via email
        // / `scrub status` rather than the exit code.
        let mut unresolved = fake_result(false);
        unresolved
            .errors
            .push("no [[target]] with label 'a' in config".to_string());
        let mut scrubbed = fake_result(true);
        scrubbed.outcome = Some(scrub::ScrubOutcome::Finished);
        let pass = fake_pass(scrub::PassStatus::Completed, vec![unresolved, scrubbed]);
        assert_eq!(exit_code_for_pass(&pass), 0);
    }

    /// bd DAS-Backup-Manager-su1b.15: a pass paused by hand, even before
    /// any scrub was launched, ends 0 so the unit ends inactive, not failed.
    #[test]
    fn exit_code_for_pass_paused_is_zero_even_with_nothing_launched() {
        let mut result = fake_result(false);
        result.paused = Some(scrub::PausedBy {
            by: "btrdasd scrub pause pid 9".into(),
            at_epoch: 1,
        });
        let pass = fake_pass(scrub::PassStatus::Paused, vec![result]);
        assert_eq!(exit_code_for_pass(&pass), 0);
        let started_paused = fake_pass(scrub::PassStatus::Paused, Vec::new());
        assert_eq!(exit_code_for_pass(&started_paused), 0);
    }

    #[test]
    fn exit_code_for_pass_singleton_skip_is_zero() {
        let pass = fake_pass(scrub::PassStatus::Skipped, Vec::new());
        assert_eq!(exit_code_for_pass(&pass), 0);
    }

    // -- exit_code_for_doctor (bd DAS-Backup-Manager-01u) --------------------
    //
    // Mirrors the exit_code_for_pass suite above. The `partial_volume_failure`
    // case is the exact regression the reviewer caught: with only `has_drift()`
    // consulted, 1-of-4 volumes failing while the rest are clean produced exit
    // 0 alongside a `DRIFT DETECTED — FAILURE` report and a failure email.

    #[test]
    fn exit_code_for_doctor_clean_is_zero() {
        let report = doctor::DriftReport {
            volumes_checked: 4,
            ..Default::default()
        };
        let outcome = doctor::DoctorOutcome::Ran(report);
        assert_eq!(exit_code_for_doctor(&outcome), 0);
    }

    #[test]
    fn exit_code_for_doctor_drift_is_one() {
        let mut report = doctor::DriftReport {
            volumes_checked: 4,
            ..Default::default()
        };
        report.missing.push(doctor::MissingSubvolume {
            volume: "/.btrfs-hdd".into(),
            source_labels: vec!["hdd-projects".into()],
            name: "ClaudeCodeProjects/new-project".into(),
        });
        let outcome = doctor::DoctorOutcome::Ran(report);
        assert_eq!(exit_code_for_doctor(&outcome), 1);
    }

    #[test]
    fn exit_code_for_doctor_partial_volume_failure_is_three() {
        // 3 of 4 volumes examined cleanly (no missing/stale among them), 1
        // failed to mount/list. `ran()` is true (volumes_checked > 0) and
        // `has_drift()` is false, but this must still be NONZERO — a volume
        // that went unchecked is exactly the kind of gap this tool exists to
        // surface, and the report/email already call it a failure.
        //
        // It is 3 rather than 1 (bd DAS-Backup-Manager-f6p) so the generated
        // unit can carry `SuccessExitStatus=1` for the drift case without also
        // swallowing this one. Drift is a finding; an unexamined volume is an
        // operational fault, and only the latter should fail the unit.
        let report = doctor::DriftReport {
            volumes_checked: 3,
            volumes_failed: vec![("/.btrfs-ssd".into(), "not mounted".into())],
            ..Default::default()
        };
        assert!(report.ran());
        assert!(!report.has_drift());
        assert!(report.not_clean());
        let outcome = doctor::DoctorOutcome::Ran(report);
        assert_eq!(exit_code_for_doctor(&outcome), 3);
    }

    /// `forget` and `purge` fail when their config cannot be read, before
    /// any lock, mount or deletion — never a silent success.
    #[test]
    fn run_deletion_fails_on_a_config_it_cannot_load() {
        let dir = tempfile::tempdir().unwrap();
        let err = run_deletion(
            "/nonexistent/index.db",
            &dir.path().join("absent.toml"),
            false,
            true,
            Deletion::Forget,
            |_, _| -> rusqlite::Result<Result<forget::ForgetPlan, forget::ForgetRefusal>> {
                panic!("nothing may be selected without a config")
            },
        )
        .unwrap_err();
        assert!(!err.to_string().is_empty());
    }

    #[test]
    fn exit_code_for_doctor_volume_left_mounted_is_an_operational_fault() {
        let report = doctor::DriftReport {
            volumes_checked: 3,
            left_mounted: vec!["/.btrfs-nvme".into()],
            missing: vec![doctor::MissingSubvolume {
                volume: "/.btrfs-nvme".into(),
                source_labels: vec!["nvme".into()],
                name: "@new".into(),
            }],
            ..Default::default()
        };
        assert_eq!(
            exit_code_for_doctor(&doctor::DoctorOutcome::Ran(report)),
            3,
            "left mounted outranks drift, like an unexamined volume"
        );
    }

    #[test]
    fn exit_code_for_doctor_volume_failure_outranks_drift() {
        // Both at once. The fault wins: a check that could not examine every
        // volume cannot assert that the drift list it produced is complete, so
        // reporting only "drift found" would overstate what the run knows.
        let mut report = doctor::DriftReport {
            volumes_checked: 3,
            volumes_failed: vec![("/.btrfs-ssd".into(), "not mounted".into())],
            ..Default::default()
        };
        report.missing.push(doctor::MissingSubvolume {
            volume: "/.btrfs-hdd".into(),
            source_labels: vec!["hdd-projects".into()],
            name: "ClaudeCodeProjects/powershell-scripts".into(),
        });
        assert!(report.has_drift());
        let outcome = doctor::DoctorOutcome::Ran(report);
        assert_eq!(
            exit_code_for_doctor(&outcome),
            3,
            "an incomplete check must not report as a mere finding"
        );
    }

    #[test]
    fn doctor_unit_does_not_fail_systemd_on_a_drift_finding() {
        // The other half of the f6p fix, and the half that actually silences
        // sentinel's "last run failed" notification. Without this line systemd
        // marks the unit failed for exit 1, which is a finding, not a fault.
        let config = Config::default();
        let unit = setup::templates::render_systemd_doctor_service(&config);
        // Match the DIRECTIVE, not the string: the explanatory comment in this
        // unit also contains the words "SuccessExitStatus=1", so a bare
        // `contains()` passes on the documentation even when the directive is
        // gone — caught by sabotaging the template and watching this stay green.
        assert!(
            unit.lines().any(|l| l.trim() == "SuccessExitStatus=1"),
            "doctor unit must not treat exit 1 (drift found) as a unit failure:\n{unit}"
        );
    }

    #[test]
    fn exit_code_for_doctor_total_failure_is_two() {
        // Every configured volume failed — nothing was ever examined.
        let report = doctor::DriftReport {
            volumes_checked: 0,
            volumes_failed: vec![
                ("/.btrfs-hdd".into(), "not mounted".into()),
                ("/.btrfs-nvme".into(), "mount failed".into()),
            ],
            ..Default::default()
        };
        assert!(!report.ran());
        let outcome = doctor::DoctorOutcome::Ran(report);
        assert_eq!(exit_code_for_doctor(&outcome), 2);
    }

    /// A deferral's reason carries the lock holder's record, which may hold a
    /// backslash and quotes: the line must still be JSON, and give the reason
    /// back exactly.
    #[test]
    fn doctor_json_gives_back_any_holder_record() {
        let dir = tempfile::tempdir().unwrap();
        let lock = dir.path().join("das-maintenance.lock");
        for record in [
            format!(
                r#"recovery-os VM session C:\vm "A" pid {}"#,
                std::process::id()
            ),
            r#"odd \ "record" \"#.to_string(),
        ] {
            std::fs::write(&lock, format!("{record}\n")).unwrap();
            let holder = buttered_dasd::maintenance::holder_of(&lock);
            assert!(holder.contains('\\') && holder.contains('"'), "{holder}");
            let reason = format!("DAS maintenance lock held by {holder} — skipping drift check");
            let line = doctor_json(&doctor::DoctorOutcome::Deferred {
                reason: reason.clone(),
            })
            .unwrap();
            let parsed: serde_json::Value =
                serde_json::from_str(&line).unwrap_or_else(|e| panic!("not JSON ({e}): {line}"));
            assert_eq!(parsed["status"], "deferred", "{line}");
            assert_eq!(parsed["reason"], reason.as_str(), "{line}");
            assert!(
                line.starts_with(r#"{"status":"deferred","reason":"#),
                "{line}"
            );
        }
    }

    /// The line for a run that happened is what it was before the deferral
    /// went through serde: same keys, same order.
    #[test]
    fn doctor_json_ran_line_is_unchanged() {
        let mut report = doctor::DriftReport {
            volumes_checked: 4,
            volumes_failed: vec![("/.btrfs-hdd".into(), "not mounted".into())],
            ..Default::default()
        };
        for name in ["a", "b"] {
            report.missing.push(doctor::MissingSubvolume {
                volume: "/.btrfs-nvme".into(),
                source_labels: vec!["nvme".into()],
                name: name.into(),
            });
        }
        assert_eq!(
            doctor_json(&doctor::DoctorOutcome::Ran(report)).unwrap(),
            r#"{"status":"ran","volumes_checked":4,"volumes_failed":1,"missing":2,"stale":0,"undelivered":0,"targets_failed":0,"targets_absent":0,"recovery_os_current":0,"recovery_os_stale":[],"recovery_os_not_checked":[],"scrub_tool_finding":false}"#
        );
    }

    #[test]
    fn doctor_json_counts_undelivered_pairs_and_unread_targets() {
        let report = doctor::DriftReport {
            volumes_checked: 1,
            targets_checked: 1,
            targets_failed: vec![("small".into(), "not mounted".into())],
            targets_absent: vec!["spare".into()],
            undelivered: vec![doctor::UndeliveredPair {
                target: "big".into(),
                source_label: "ssd".into(),
                subvolume: "@data".into(),
                snapshot_name: "data".into(),
                newest: None,
                age_days: None,
                limit_days: 3,
            }],
            ..Default::default()
        };
        assert_eq!(
            doctor_json(&doctor::DoctorOutcome::Ran(report)).unwrap(),
            r#"{"status":"ran","volumes_checked":1,"volumes_failed":0,"missing":0,"stale":0,"undelivered":1,"targets_failed":1,"targets_absent":1,"recovery_os_current":0,"recovery_os_stale":[],"recovery_os_not_checked":[],"scrub_tool_finding":false}"#
        );
    }

    fn stale_os(drive: &str) -> doctor::StaleRecoveryOs {
        doctor::StaleRecoveryOs {
            drive: drive.into(),
            checked: "2026-11-09 03:40 UTC".into(),
            age_days: Some(174),
            reasons: vec!["never upgraded since install on 2026-04-12 (174 days)".into()],
        }
    }

    /// A stale recovery OS is drift: exit 1 (the unit counts it a success); a
    /// volume or target that could not be read outranks it with 3; one that
    /// could not be judged is no finding and no fault: 0 (bd xd3).
    #[test]
    fn exit_code_for_doctor_stale_recovery_os_is_one_and_a_mount_failure_outranks_it() {
        let mut report = doctor::DriftReport {
            volumes_checked: 1,
            recovery_os_stale: vec![stale_os("recov-a")],
            ..Default::default()
        };
        assert_eq!(
            exit_code_for_doctor(&doctor::DoctorOutcome::Ran(report.clone())),
            1
        );
        report.volumes_failed = vec![("/vol".into(), "not mounted".into())];
        assert_eq!(
            exit_code_for_doctor(&doctor::DoctorOutcome::Ran(report.clone())),
            3
        );
        report.volumes_failed.clear();
        report.targets_failed = vec![("small".into(), "not mounted".into())];
        assert_eq!(exit_code_for_doctor(&doctor::DoctorOutcome::Ran(report)), 3);
        let not_judged = doctor::DriftReport {
            volumes_checked: 1,
            recovery_os_not_checked: vec![("recov-a".into(), "no reading".into())],
            recovery_os_current: 1,
            ..Default::default()
        };
        assert_eq!(
            exit_code_for_doctor(&doctor::DoctorOutcome::Ran(not_judged)),
            0
        );
    }

    #[test]
    fn doctor_json_names_each_stale_and_unchecked_recovery_os() {
        let report = doctor::DriftReport {
            volumes_checked: 1,
            recovery_os_stale: vec![stale_os("recov-a")],
            recovery_os_not_checked: vec![("recov-b".into(), "no \"reading\" yet".into())],
            recovery_os_current: 2,
            ..Default::default()
        };
        let line = doctor_json(&doctor::DoctorOutcome::Ran(report)).unwrap();
        let v: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(v["recovery_os_current"], 2);
        assert_eq!(v["recovery_os_stale"][0]["drive"], "recov-a");
        assert_eq!(v["recovery_os_stale"][0]["age_days"], 174);
        assert_eq!(
            v["recovery_os_stale"][0]["reasons"][0],
            "never upgraded since install on 2026-04-12 (174 days)"
        );
        assert_eq!(v["recovery_os_not_checked"][0]["drive"], "recov-b");
        assert_eq!(v["recovery_os_not_checked"][0]["why"], "no \"reading\" yet");
    }

    #[test]
    fn doctor_json_has_empty_recovery_os_lists_when_there_is_no_mirror() {
        let line = doctor_json(&doctor::DoctorOutcome::Ran(doctor::DriftReport {
            volumes_checked: 1,
            ..Default::default()
        }))
        .unwrap();
        let v: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(v["recovery_os_stale"], serde_json::json!([]));
        assert_eq!(v["recovery_os_not_checked"], serde_json::json!([]));
        assert_eq!(v["recovery_os_current"], 0);
    }

    /// The delivery check (bd DAS-Backup-Manager-sp78.7): a pair a target
    /// holds no recent snapshot of is drift, exit 1 like the others; a target
    /// that could not be read is the malfunction, exit 3, and outranks it.
    #[test]
    fn exit_code_for_doctor_undelivered_is_one_and_an_unread_target_is_three() {
        let undelivered = doctor::UndeliveredPair {
            target: "big".into(),
            source_label: "ssd".into(),
            subvolume: "@data".into(),
            snapshot_name: "data".into(),
            newest: None,
            age_days: None,
            limit_days: 3,
        };
        let mut report = doctor::DriftReport {
            volumes_checked: 1,
            targets_checked: 1,
            undelivered: vec![undelivered],
            ..Default::default()
        };
        assert_eq!(
            exit_code_for_doctor(&doctor::DoctorOutcome::Ran(report.clone())),
            1
        );
        report.targets_failed = vec![("small".into(), "not mounted".into())];
        assert_eq!(exit_code_for_doctor(&doctor::DoctorOutcome::Ran(report)), 3);
        let unread_only = doctor::DriftReport {
            volumes_checked: 1,
            targets_failed: vec![("small".into(), "not mounted".into())],
            ..Default::default()
        };
        assert_eq!(
            exit_code_for_doctor(&doctor::DoctorOutcome::Ran(unread_only)),
            3
        );
    }

    #[test]
    fn exit_code_for_doctor_deferred_is_zero() {
        let outcome = doctor::DoctorOutcome::Deferred {
            reason: "maintenance lock held".into(),
        };
        assert_eq!(exit_code_for_doctor(&outcome), 0);
    }

    // ---- subvol expire: the index follows the deletes ----

    #[test]
    fn expire_failed_does_not_open_the_database_when_nothing_was_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("index.db");
        assert!(!expire_failed(false, &[], &[], &db));
        assert!(!db.exists(), "the database must not be created");
        assert!(
            expire_failed(true, &[], &[], &db),
            "an expiry failure stays a failure"
        );
    }

    #[test]
    fn expire_failed_is_true_when_deleted_snapshots_cannot_be_pruned_from_the_index() {
        let dir = tempfile::tempdir().unwrap();
        // A directory is not a database.
        let deleted = [PathBuf::from("/mnt/t/gone.20260101")];
        assert!(expire_failed(false, &deleted, &deleted, dir.path()));
    }

    #[test]
    fn expire_prunes_exactly_the_deleted_snapshots_from_the_index() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("index.db");
        {
            let db = Database::open(&db_path).unwrap();
            db.insert_snapshot("gone", "20260101", "s", "/mnt/t/gone.20260101")
                .unwrap();
            db.insert_snapshot("kept", "20260101", "s", "/mnt/t/kept.20260101")
                .unwrap();
        }
        let deleted = [PathBuf::from("/mnt/t/gone.20260101")];
        assert!(!expire_failed(false, &deleted, &deleted, &db_path));

        let left = Database::open(&db_path).unwrap().list_snapshots().unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].path, "/mnt/t/kept.20260101");
    }

    // --- walk and restore wait for the maintenance lock (bd DAS-Backup-Manager-frb)
    //
    // Each command runs against a scratch lock and a config with no targets,
    // so its mount step mounts nothing. `restore file` and `restore snapshot`
    // then stop at their source policy ("no backup targets are configured") —
    // before anything is copied or `btrfs` is run — which is how a test sees
    // that they got past the lock and the mount step.

    use buttered_dasd::maintenance::{LockSite, MaintenanceHeld};
    use std::sync::Arc;
    use std::sync::mpsc::{self, RecvTimeoutError};
    use std::time::Duration;

    /// How long a command that must wait is watched to be sure it is blocked.
    /// Only the "must wait" checks use it: a starved thread there reads as
    /// waiting, which is the expected outcome, never a false failure.
    const STILL_WAITING: Duration = Duration::from_millis(300);
    /// Ceiling for a command that must finish (proceed, fail or defer at once).
    /// It returns the moment the command does, so only a real hang waits this
    /// long. A short one made a thread starved by host load read as "waited for
    /// the lock" (bd DAS-Backup-Manager-2kb1.7).
    const FINISHES: Duration = Duration::from_secs(30);

    /// Every log line a command wrote.
    #[derive(Default)]
    struct Logged(Mutex<Vec<String>>);

    impl ProgressCallback for Logged {
        fn on_stage(&self, _: &str, _: u64) {}
        fn on_progress(&self, _: u64, _: u64, _: &str) {}
        fn on_throughput(&self, _: u64) {}
        fn on_log(&self, _: LogLevel, message: &str) {
            self.0.lock().unwrap().push(message.to_string());
        }
        fn on_complete(&self, _: bool, _: &str) {}
    }

    impl Logged {
        fn waiting_lines(&self) -> Vec<String> {
            self.0
                .lock()
                .unwrap()
                .iter()
                .filter(|l| l.starts_with("Waiting for the DAS maintenance lock"))
                .cloned()
                .collect()
        }
    }

    /// A temp dir holding the lock file, a config with no targets that allows
    /// restores into the dir, a snapshot with one file, and the index.
    struct LockRig {
        dir: tempfile::TempDir,
    }

    impl LockRig {
        fn new() -> Arc<Self> {
            let dir = tempfile::tempdir().unwrap();
            let mut cfg = Config::default();
            cfg.restore.allowed_roots = vec![dir.path().to_string_lossy().into_owned()];
            cfg.save(&dir.path().join("config.toml")).unwrap();
            std::fs::create_dir(dir.path().join("snap")).unwrap();
            std::fs::write(dir.path().join("snap/hello.txt"), "hi").unwrap();
            Arc::new(Self { dir })
        }

        fn path(&self, name: &str) -> PathBuf {
            self.dir.path().join(name)
        }

        fn lock(&self, delegated: Option<&str>) -> CliLock {
            CliLock {
                site: LockSite {
                    path: self.path("das-maintenance.lock"),
                    poll: Duration::from_millis(10),
                },
                delegated: delegated.map(Into::into),
            }
        }

        /// Another job takes the lock and records itself.
        fn hold(&self) -> MaintenanceHeld {
            MaintenanceHeld::try_acquire_at(&self.path("das-maintenance.lock"), "test holder")
                .unwrap()
                .expect("the scratch lock is free")
        }
    }

    #[derive(Clone, Copy, Debug)]
    enum Cmd {
        Walk,
        RestoreFile,
        RestoreSnapshot,
        RestoreBrowse,
    }

    /// Run one command on the rig; errors as text.
    fn run_cmd(
        rig: &LockRig,
        cmd: Cmd,
        no_wait: bool,
        delegated: Option<&str>,
        logs: &Logged,
    ) -> Result<Ran, String> {
        let lock = rig.lock(delegated);
        let run = Interactive {
            json: false,
            no_wait,
            lock: &lock,
            progress: logs,
        };
        let config = rig.path("config.toml");
        let (snap, dest) = (rig.path("snap"), rig.path("restored"));
        match cmd {
            Cmd::Walk => cmd_walk(
                rig.dir.path(),
                &rig.path("index.db").to_string_lossy(),
                &config,
                &run,
            ),
            Cmd::RestoreFile => {
                cmd_restore_file(&snap, &dest, &["hello.txt".to_string()], &config, &run)
            }
            Cmd::RestoreSnapshot => cmd_restore_snapshot(&snap, &dest, &config, &run),
            Cmd::RestoreBrowse => cmd_restore_browse(&snap, None, &config, &run),
        }
        .map_err(|e| e.to_string())
    }

    /// [`run_cmd`] on a thread: what it returned within [`FINISHES`], or `None`
    /// while it is still running. A command that should not wait, but does,
    /// then fails its test instead of hanging it.
    fn run_cmd_within(
        rig: &Arc<LockRig>,
        cmd: Cmd,
        no_wait: bool,
        delegated: Option<String>,
    ) -> (Option<Result<Ran, String>>, Arc<Logged>) {
        let logs = Arc::new(Logged::default());
        let (tx, rx) = mpsc::channel();
        let (cmd_rig, cmd_logs) = (rig.clone(), logs.clone());
        std::thread::spawn(move || {
            let _ = tx.send(run_cmd(
                &cmd_rig,
                cmd,
                no_wait,
                delegated.as_deref(),
                &cmd_logs,
            ));
        });
        (rx.recv_timeout(FINISHES).ok(), logs)
    }

    /// Whether `out` is what the command does once it is past the lock.
    #[track_caller]
    fn assert_proceeded(cmd: Cmd, out: &Result<Ran, String>) {
        match cmd {
            Cmd::Walk | Cmd::RestoreBrowse => assert_eq!(out, &Ok(Ran::Done), "{cmd:?}"),
            Cmd::RestoreFile | Cmd::RestoreSnapshot => assert!(
                matches!(out, Err(e) if e.contains("no backup targets are configured")),
                "{cmd:?} must reach its source policy, got {out:?}"
            ),
        }
    }

    fn proceeds_at_once_when_the_lock_is_free(cmd: Cmd) {
        let rig = LockRig::new();
        let (out, logs) = run_cmd_within(&rig, cmd, false, None);
        let out = out.unwrap_or_else(|| panic!("{cmd:?} waited for a free lock"));
        assert_proceeded(cmd, &out);
        assert!(logs.waiting_lines().is_empty(), "nothing to wait for");
        // It held the lock while it ran, and let it go when done.
        assert!(rig.hold().path().exists());
    }

    fn waits_while_the_lock_is_held_then_proceeds(cmd: Cmd) {
        let rig = LockRig::new();
        let holder = rig.hold();
        let logs = Arc::new(Logged::default());
        let (tx, rx) = mpsc::channel();
        let (cmd_rig, cmd_logs) = (rig.clone(), logs.clone());
        let worker = std::thread::spawn(move || {
            tx.send(run_cmd(&cmd_rig, cmd, false, None, &cmd_logs))
                .unwrap();
        });

        assert!(
            matches!(
                rx.recv_timeout(STILL_WAITING),
                Err(RecvTimeoutError::Timeout)
            ),
            "{cmd:?} must wait while another job holds the lock"
        );
        assert!(
            !rig.path("index.db").exists() && !rig.path("restored").exists(),
            "{cmd:?} did work before it had the lock"
        );
        let waiting = logs.waiting_lines();
        assert_eq!(waiting.len(), 1, "{cmd:?}: {waiting:?}");
        assert!(
            waiting[0].contains(&format!("held by test holder pid {}", std::process::id())),
            "{}",
            waiting[0]
        );

        drop(holder);
        let out = rx
            .recv_timeout(FINISHES)
            .unwrap_or_else(|_| panic!("{cmd:?} must proceed once the lock is released"));
        assert_proceeded(cmd, &out);
        worker.join().unwrap();
    }

    fn with_no_wait_defers_while_the_lock_is_held(cmd: Cmd) {
        let rig = LockRig::new();
        let holder = rig.hold();
        let (out, logs) = run_cmd_within(&rig, cmd, true, None);
        assert_eq!(out, Some(Ok(Ran::Deferred)), "{cmd:?} must defer at once");
        assert!(
            logs.waiting_lines().is_empty(),
            "deferring announces no wait"
        );
        assert!(
            !rig.path("index.db").exists() && !rig.path("restored").exists(),
            "{cmd:?} did work although it deferred"
        );
        drop(holder);
    }

    #[test]
    fn walk_proceeds_at_once_when_the_lock_is_free() {
        proceeds_at_once_when_the_lock_is_free(Cmd::Walk);
    }

    #[test]
    fn walk_waits_while_the_lock_is_held_then_proceeds() {
        waits_while_the_lock_is_held_then_proceeds(Cmd::Walk);
    }

    #[test]
    fn walk_with_no_wait_defers_while_the_lock_is_held() {
        with_no_wait_defers_while_the_lock_is_held(Cmd::Walk);
    }

    #[test]
    fn restore_file_proceeds_at_once_when_the_lock_is_free() {
        proceeds_at_once_when_the_lock_is_free(Cmd::RestoreFile);
    }

    #[test]
    fn restore_file_waits_while_the_lock_is_held_then_proceeds() {
        waits_while_the_lock_is_held_then_proceeds(Cmd::RestoreFile);
    }

    #[test]
    fn restore_file_with_no_wait_defers_while_the_lock_is_held() {
        with_no_wait_defers_while_the_lock_is_held(Cmd::RestoreFile);
    }

    #[test]
    fn restore_snapshot_proceeds_at_once_when_the_lock_is_free() {
        proceeds_at_once_when_the_lock_is_free(Cmd::RestoreSnapshot);
    }

    #[test]
    fn restore_snapshot_waits_while_the_lock_is_held_then_proceeds() {
        waits_while_the_lock_is_held_then_proceeds(Cmd::RestoreSnapshot);
    }

    #[test]
    fn restore_snapshot_with_no_wait_defers_while_the_lock_is_held() {
        with_no_wait_defers_while_the_lock_is_held(Cmd::RestoreSnapshot);
    }

    #[test]
    fn restore_browse_proceeds_at_once_when_the_lock_is_free() {
        proceeds_at_once_when_the_lock_is_free(Cmd::RestoreBrowse);
    }

    #[test]
    fn restore_browse_waits_while_the_lock_is_held_then_proceeds() {
        waits_while_the_lock_is_held_then_proceeds(Cmd::RestoreBrowse);
    }

    #[test]
    fn restore_browse_with_no_wait_defers_while_the_lock_is_held() {
        with_no_wait_defers_while_the_lock_is_held(Cmd::RestoreBrowse);
    }

    // --- what walk and restore print ------------------------------------------

    fn walked(removed: usize) -> (indexer::WalkResult, rusqlite::Result<reconcile::PruneStats>) {
        let result = indexer::WalkResult {
            snapshots_discovered: 5,
            snapshots_indexed: 2,
            snapshots_skipped: 3,
            presence_recorded: 3,
            results: vec![indexer::IndexResult {
                snapshot_id: 1,
                files_total: 10,
                files_new: 4,
                files_extended: 3,
                files_changed: 2,
                scan_errors: 1,
            }],
        };
        let stats = reconcile::PruneStats {
            snapshots_removed: removed,
            spans_repaired: 6,
            spans_removed: 7,
            files_removed: 8,
            snapshots_renamed: 0,
        };
        (result, Ok(stats))
    }

    #[test]
    fn walk_prints_its_counts_the_reconcile_and_each_snapshot() {
        let counts = "Discovered: 5 snapshots\nIndexed:    2 new\nSkipped:    3 already indexed\n";
        let files = "  10 files (4 new, 3 extended, 2 changed, 1 errors)\n";
        let (result, nothing_pruned) = walked(0);
        assert_eq!(
            walk_report(false, &result, &nothing_pruned),
            (
                format!("{counts}Reconciled: index already consistent\n{files}"),
                None
            )
        );
        let (result, one_pruned) = walked(1);
        assert_eq!(
            walk_report(false, &result, &one_pruned),
            (
                format!(
                    "{counts}Reconciled: 1 stale snapshots pruned (6 spans repaired, 7 removed, \
                     8 files dropped)\n{files}"
                ),
                None
            )
        );
    }

    #[test]
    fn walk_says_when_the_reconcile_only_renamed() {
        let (result, stats) = walked(0);
        let renamed = stats.map(|s| reconcile::PruneStats {
            snapshots_renamed: 1,
            ..s
        });
        let (out, _) = walk_report(false, &result, &renamed);
        assert!(
            out.contains("Reconciled: 1 snapshots gone from the source"),
            "{out}"
        );
        assert!(!out.contains("already consistent"), "{out}");
    }

    #[test]
    fn walk_warns_when_the_reconcile_failed_and_prints_json_alone() {
        let (result, _) = walked(0);
        let failed: rusqlite::Result<reconcile::PruneStats> =
            Err(rusqlite::Error::QueryReturnedNoRows);
        let (out, warning) = walk_report(false, &result, &failed);
        assert!(!out.contains("Reconciled"), "{out}");
        assert_eq!(
            warning.as_deref(),
            Some("Warning: reconcile failed: Query returned no rows")
        );
        assert_eq!(
            walk_report(true, &result, &failed),
            (
                "{\"discovered\":5,\"indexed\":2,\"skipped\":3}\n".to_string(),
                None
            )
        );
    }

    #[test]
    fn restore_prints_a_summary_and_each_error() {
        let result = restore::RestoreResult {
            files_restored: Some(2),
            bytes_restored: 2048,
            errors: vec!["a: gone".into(), "b: denied".into()],
            duration_secs: 3,
        };
        assert_eq!(
            restored_report(false, &result),
            (
                format!("Restored 2 files ({}) in 3s\n", report::format_bytes(2048)),
                vec![
                    "  ERROR: a: gone".to_string(),
                    "  ERROR: b: denied".to_string()
                ]
            )
        );
        assert_eq!(
            restored_report(true, &result),
            (
                "{\"files_restored\":2,\"bytes_restored\":2048,\"errors\":2,\"duration_secs\":3}\n"
                    .to_string(),
                Vec::<String>::new()
            )
        );
    }

    #[test]
    fn a_restore_that_counted_no_files_never_prints_zero() {
        // bd DAS-Backup-Manager-eg4j.16: a send/receive restore.
        let result = restore::RestoreResult {
            files_restored: None,
            bytes_restored: 2048,
            errors: Vec::new(),
            duration_secs: 3,
        };
        assert_eq!(
            restored_report(false, &result),
            (
                format!(
                    "Restored whole snapshot (file count not taken) ({}) in 3s\n",
                    report::format_bytes(2048)
                ),
                Vec::<String>::new()
            )
        );
        assert_eq!(
            restored_report(true, &result),
            (
                "{\"files_restored\":null,\"bytes_restored\":2048,\"errors\":0,\"duration_secs\":3}\n"
                    .to_string(),
                Vec::<String>::new()
            )
        );
    }

    #[test]
    fn browse_lists_the_entries_as_text_and_as_json() {
        let entry = |name: &str, size: u64, mtime: i64, is_dir: bool| restore::BrowseEntry {
            path: name.to_string(),
            name: name.to_string(),
            size,
            mtime,
            is_dir,
        };
        let entries = vec![
            entry("etc", 0, 1, true),
            entry("a\"b", 5, 2, false),
            entry("c", 7, 3, false),
        ];
        assert_eq!(
            browse_listing(false, &entries),
            format!(
                "d {:>12} etc\n- {:>12} a\"b\n- {:>12} c\n(3 entries)\n",
                "-",
                report::format_bytes(5),
                report::format_bytes(7)
            )
        );
        assert_eq!(
            browse_listing(true, &entries),
            r#"[{"path":"etc","name":"etc","size":0,"mtime":1,"is_dir":true},{"path":"a\"b","name":"a\"b","size":5,"mtime":2,"is_dir":false},{"path":"c","name":"c","size":7,"mtime":3,"is_dir":false}]"#
                .to_string()
                + "\n"
        );
        assert_eq!(browse_listing(true, &[]), "[]\n");
        assert_eq!(browse_listing(false, &[]), "(0 entries)\n");
    }

    /// A `forget`/`purge` dry run mounts report-only: it never signals
    /// another program's process nor unmounts its mount (bd su1b.31).
    #[test]
    fn a_forget_or_purge_dry_run_mounts_report_only() {
        let real: DeletionMounter = mount::ensure_targets_mounted;
        let dry: DeletionMounter = mount::ensure_targets_mounted_dry_run;
        assert_eq!(deletion_mounter(true) as usize, dry as usize);
        assert_eq!(deletion_mounter(false) as usize, real as usize);
    }

    #[test]
    fn only_purge_deletes_the_source_copy() {
        assert!(Deletion::Purge.deletes_on_source());
        assert!(!Deletion::Forget.deletes_on_source());
    }

    #[test]
    fn forget_and_purge_fail_on_a_config_they_cannot_read() {
        let out = run_deletion(
            "/nonexistent-frb/index.db",
            Path::new("/nonexistent-frb/config.toml"),
            false,
            true,
            Deletion::Forget,
            |_, _| Ok(Err(forget::ForgetRefusal::NoMatch)),
        );
        assert!(out.is_err(), "nothing can be done without the config");
    }

    #[test]
    fn a_deferral_exits_75_and_a_finished_run_does_not() {
        assert_eq!(ran_exit_code(&Ran::Deferred), Some(75));
        assert_eq!(ran_exit_code(&Ran::Done), None);
    }

    #[test]
    fn a_restore_with_errors_exits_3_like_every_run_that_began_and_failed() {
        // bd hlj4: the ERROR lines went to stderr and the command exited 0.
        assert_eq!(
            ran_exit_code(&Ran::Failed),
            Some(backup::BootStep::mount_failure_exit_code())
        );
        assert_eq!(ran_exit_code(&Ran::Failed), Some(3));
    }

    fn restore_result(errors: &[&str]) -> restore::RestoreResult {
        restore::RestoreResult {
            files_restored: Some(4),
            bytes_restored: 43_181_600,
            errors: errors.iter().map(|e| e.to_string()).collect(),
            duration_secs: 0,
        }
    }

    #[test]
    fn a_restore_that_reported_any_error_failed() {
        assert_eq!(
            restored_outcome(&restore_result(&["Path traversal blocked: 'x'"])),
            Ran::Failed
        );
        assert_eq!(restored_outcome(&restore_result(&[])), Ran::Done);
    }

    /// `backup-run.sh` runs `walk` while it holds the lock on fd 8 and names
    /// that descriptor; waiting there would wait for the caller forever.
    #[test]
    fn a_hold_handed_down_by_the_caller_is_used_instead_of_waiting() {
        use std::os::fd::AsRawFd;
        let rig = LockRig::new();
        let parent = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(rig.path("das-maintenance.lock"))
            .unwrap();
        // SAFETY: flock on a descriptor `parent` owns.
        let rc = unsafe { libc::flock(parent.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        assert_eq!(rc, 0, "the caller holds the lock");

        let fd = parent.as_raw_fd().to_string();
        let (out, logs) = run_cmd_within(&rig, Cmd::Walk, false, Some(fd));
        assert_eq!(
            out,
            Some(Ok(Ran::Done)),
            "the handed-down hold is used at once"
        );
        assert!(logs.waiting_lines().is_empty());
        // The caller's hold survives the command.
        assert!(
            MaintenanceHeld::try_acquire_at(&rig.path("das-maintenance.lock"), "x")
                .unwrap()
                .is_none()
        );
    }

    /// The caller holds the lock (and recorded itself) but runs the command
    /// without handing the hold down: waiting would wait for the caller, which
    /// waits for the command. It fails at once instead, with or without
    /// `--no-wait` — this test process's real parent stands in for the caller.
    #[test]
    fn a_command_whose_own_caller_holds_the_lock_fails_instead_of_waiting() {
        let rig = LockRig::new();
        let caller = std::os::unix::process::parent_id();
        let lock = scrub::FileLock::try_acquire(rig.path("das-maintenance.lock"))
            .unwrap()
            .expect("the scratch lock is free");
        std::fs::write(
            rig.path("das-maintenance.lock"),
            format!("backup-run.sh pid {caller}\n"),
        )
        .unwrap();
        for no_wait in [false, true] {
            let (out, logs) = run_cmd_within(&rig, Cmd::Walk, no_wait, None);
            let err = out
                .expect("fails at once, never waits for its caller")
                .expect_err("a lock its own caller holds must fail the command");
            assert!(
                err.contains(&format!(
                    "held by my own caller (pid {caller}, backup-run.sh pid {caller})"
                )),
                "{err}"
            );
            assert!(err.contains("DAS_MAINTENANCE_LOCK_FD"), "{err}");
            assert!(logs.waiting_lines().is_empty(), "no wait was announced");
            assert!(!rig.path("index.db").exists(), "nothing ran");
        }
        drop(lock);
    }

    #[test]
    fn a_hold_handed_down_that_does_not_hold_the_lock_fails_instead_of_waiting() {
        use std::os::fd::AsRawFd;
        let rig = LockRig::new();
        let holder = rig.hold();
        let bystander = std::fs::File::open(rig.path("das-maintenance.lock")).unwrap();
        let fd = bystander.as_raw_fd().to_string();
        for named in [fd.as_str(), "eight"] {
            let (out, _) = run_cmd_within(&rig, Cmd::Walk, false, Some(named.into()));
            let err = out
                .expect("a hold that cannot be proven fails at once, never waits")
                .expect_err("a hold that cannot be proven must fail");
            assert!(err.contains("DAS_MAINTENANCE_LOCK_FD"), "{err}");
            assert!(!rig.path("index.db").exists(), "nothing ran");
        }
        drop(holder);
    }

    #[test]
    fn run_reconcile_prunes_a_snapshot_absent_from_a_verified_root_unless_dry_run() {
        let root = tempfile::tempdir().unwrap();
        let root_s = root.path().to_string_lossy().to_string();
        let gone = format!("{root_s}/series.20260101T0000");
        let cfg = Config {
            targets: vec![test_target("t", "uuid", &root_s)],
            ..Default::default()
        };
        let verified = reconcile::VerifiedRoots {
            roots: vec![root_s.clone()],
            ..Default::default()
        };
        let db_dir = tempfile::tempdir().unwrap();
        let database = Database::open(db_dir.path().join("i.db")).unwrap();
        database
            .insert_snapshot("series", "20260101T0000", "src", &gone)
            .unwrap();

        let dry = run_reconcile(&database, &cfg, &verified, true).unwrap();
        assert_eq!(dry, reconcile::PruneStats::default());
        assert_eq!(
            database.list_snapshots().unwrap().len(),
            1,
            "dry run keeps the row"
        );

        let real = run_reconcile(&database, &cfg, &verified, false).unwrap();
        assert_eq!(real.snapshots_removed, 1);
        assert!(database.list_snapshots().unwrap().is_empty(), "row pruned");
    }

    #[test]
    fn run_reconcile_keeps_a_source_named_row_while_the_source_is_not_mounted() {
        let dir = tempfile::tempdir().unwrap();
        let volume = dir.path().to_string_lossy().to_string();
        let mut cfg = Config::default();
        cfg.sources.push(buttered_dasd::config::Source {
            label: "src".into(),
            volume: volume.clone(),
            subvolumes: Vec::new(),
            device: "UUID=none".into(),
            snapshot_dir: "snaps".into(),
            target_subdirs: Vec::new(),
            target_labels: Vec::new(),
            static_subvolumes: Vec::new(),
        });
        let database = Database::open(":memory:").unwrap();
        let gone = format!("{volume}/snaps/series.20260101T0000");
        database
            .insert_snapshot("series", "20260101T0000", "src", &gone)
            .unwrap();
        let (plan, _) =
            reconcile_index(&database, &cfg, &reconcile::VerifiedRoots::default(), false).unwrap();
        assert_eq!(
            plan.kept,
            vec![format!("{gone}: source src: {volume} is not mounted")]
        );
        assert_eq!(database.list_snapshots().unwrap().len(), 1);
    }

    #[test]
    fn checked_roots_keeps_a_mounted_serial_only_target_and_names_it_unchecked() {
        let mut target = test_target("serial-only", "", "/");
        target.mount_uuid = None;
        let cfg = Config {
            targets: vec![target],
            ..Default::default()
        };
        let verified = checked_roots(&cfg);
        assert_eq!(verified.roots, vec!["/".to_string()]);
        assert_eq!(verified.unchecked, vec!["serial-only".to_string()]);
        assert!(verified.refused.is_empty());
    }

    // --- doctor email through the mailer seam (bd DAS-Backup-Manager-1x76) --

    /// Keeps what it is given; answers as told.
    struct Recorder {
        sent: Mutex<Vec<report::MailMessage>>,
        answer: Result<(), String>,
    }

    impl Recorder {
        fn answering(answer: Result<(), String>) -> Self {
            Self {
                sent: Mutex::new(Vec::new()),
                answer,
            }
        }
    }

    impl report::Mailer for Recorder {
        fn send(&self, message: &report::MailMessage) -> Result<(), String> {
            self.sent.lock().unwrap().push(message.clone());
            self.answer.clone()
        }

        /// Fixed, so the test holds whatever DAS_REPORT_TO / DAS_REPORT_FROM say.
        fn context(&self) -> report::MailContext {
            report::MailContext {
                hostname: "nas.example.org".into(),
                now: "2026-11-01 01:02".into(),
                to_override: None,
                from_override: None,
            }
        }
    }

    fn doctor_mail_config() -> Config {
        let mut cfg = Config::default();
        cfg.email.enabled = true;
        cfg.email.to = "ops@example.org".into();
        cfg.email.from = "das@example.org".into();
        // Unreachable: never the live relay's port (bd 1x76).
        cfg.email.smtp_host = "127.0.0.1".into();
        cfg.email.smtp_port = 1;
        cfg
    }

    #[test]
    fn a_doctor_report_goes_to_the_mailer_as_a_doctor_report_and_says_what_became_of_it() {
        let cfg = doctor_mail_config();
        for (could_not_run, sent_line, failed_line) in [
            (
                true,
                "Doctor failure report emailed",
                "Could not send doctor failure report email: relay down",
            ),
            (
                false,
                "Doctor report emailed",
                "Could not send doctor report email: relay down",
            ),
        ] {
            let ok = Recorder::answering(Ok(()));
            assert_eq!(
                email_doctor_report("DRIFT — FAILURE\n", &cfg, could_not_run, &ok),
                sent_line
            );
            let sent = ok.sent.lock().unwrap().clone();
            assert_eq!(sent.len(), 1);
            assert_eq!(sent[0].body, "DRIFT — FAILURE\n");
            assert_eq!(
                sent[0].subject,
                "[DAS Doctor] nas.example.org — FAILURE — 2026-11-01 01:02"
            );
            assert_eq!(sent[0].from, "DAS Doctor (nas) <das@example.org>");
            assert_eq!(sent[0].to, "ops@example.org");

            let down = Recorder::answering(Err("relay down".into()));
            assert_eq!(
                email_doctor_report("x", &cfg, could_not_run, &down),
                failed_line
            );
        }
        let mut off = doctor_mail_config();
        off.email.enabled = false;
        let ok = Recorder::answering(Ok(()));
        assert_eq!(
            email_doctor_report("x", &off, false, &ok),
            "Could not send doctor report email: Email is not enabled in config"
        );
        assert!(ok.sent.lock().unwrap().is_empty());
    }

    /// The binary's test build links the library with the `test-overrides`
    /// feature, so its production mailer refuses as the library's own tests'
    /// does: nothing a `btrdasd` test runs can spawn mailx.
    #[test]
    fn this_test_build_of_the_binary_never_spawns_mailx() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("ran");
        let stub = dir.path().join("mailx-stub");
        // The stub is made by `install` from a draft, so this process never
        // holds a write descriptor on it: one inherited by another test's
        // fork fails the probe's exec with ETXTBSY (bd DAS-Backup-Manager-1x76).
        let draft = dir.path().join("mailx-stub.draft");
        std::fs::write(
            &draft,
            format!(
                "#!/bin/bash\nprintf '%s\\n' \"$@\" >>'{}'\ncat >/dev/null\nexit 0\n",
                marker.display()
            ),
        )
        .unwrap();
        let installed = std::process::Command::new("install")
            .arg("-m")
            .arg("755")
            .arg(&draft)
            .arg(&stub)
            .status()
            .unwrap();
        assert!(installed.success(), "install {} failed", stub.display());
        // Its stdin is null: the stub drains it, and an inherited one would
        // never end.
        let probe = std::process::Command::new(&stub)
            .arg("probe")
            .stdin(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(probe.success() && marker.exists(), "the stub records a run");
        std::fs::remove_file(&marker).unwrap();

        let program: &'static str = Box::leak(stub.to_string_lossy().into_owned().into_boxed_str());
        let line = email_doctor_report(
            "x",
            &doctor_mail_config(),
            false,
            &report::Mailx::new(program),
        );
        assert_eq!(
            line,
            format!(
                "Could not send doctor report email: {program} not run: a test build never mails (bd DAS-Backup-Manager-1x76)"
            )
        );
        assert!(!marker.exists(), "nothing was spawned");
    }

    // --- bd DAS-Backup-Manager-su1b.34: clear-target and raid accept ------

    type Clearing = std::cell::RefCell<Vec<(String, bool)>>;

    /// A clearer that records each call (target label, hold delegated) and
    /// answers `answer`.
    fn recording_clearer<'a>(
        seen: &'a Clearing,
        answer: mount::ClearTarget,
    ) -> impl Fn(&Target, &maintenance::MaintenanceHeld) -> mount::ClearTarget + 'a {
        move |t, h| {
            seen.borrow_mut().push((t.label.clone(), h.is_delegated()));
            answer.clone()
        }
    }

    fn refuse_to_clear(_: &Target, _: &maintenance::MaintenanceHeld) -> mount::ClearTarget {
        panic!("the clearing ran although the command could not start");
    }

    #[test]
    fn clear_target_cannot_run_is_exit_2_with_its_reason_and_clears_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = mount_target_config(dir.path(), &dir.path().to_string_lossy());
        let (_held, lock) = handed_down_lock(dir.path());
        let none = CliLock {
            site: lock.site.clone(),
            delegated: None,
        };
        let garbage = CliLock {
            site: lock.site.clone(),
            delegated: Some("not-a-number".into()),
        };
        let not_the_lock = CliLock {
            site: lock.site.clone(),
            delegated: Some("999999".into()),
        };
        let run = |label: &str, config: &Path, leftover: bool, lock: &CliLock| {
            clear_target_outcome(label, config, leftover, lock, &refuse_to_clear)
        };

        let (line, code) = run("pair", &dir.path().join("absent.toml"), false, &lock);
        assert_eq!(code, 2);
        assert!(
            line.starts_with("CLEAR TARGET: CANNOT-RUN  (cannot read ")
                && line.contains("absent.toml"),
            "{line}"
        );
        assert_eq!(
            run("nobody", &cfg, false, &lock),
            (
                "CLEAR TARGET: CANNOT-RUN  (no [[target]] labelled 'nobody')".to_string(),
                2
            )
        );
        let (line, code) = run("pair", &cfg, false, &none);
        assert_eq!(code, 2);
        assert!(
            line.contains("only under a maintenance lock handed down by DAS_MAINTENANCE_LOCK_FD"),
            "{line}"
        );
        let (line, code) = run("pair", &cfg, true, &garbage);
        assert_eq!(code, 2);
        assert!(line.contains("is not a descriptor number"), "{line}");
        let (line, code) = run("pair", &cfg, false, &not_the_lock);
        assert_eq!(code, 2);
        assert!(line.contains("is not an open descriptor"), "{line}");

        // Without --leftover the target must have a mount_uuid (one serial is
        // enough: bd eg4j.19); with it, any target will do.
        let mut one = Config::load(&cfg).unwrap();
        one.targets[0].serials = vec!["SERIAL11".into()];
        one.targets[0].mount_uuid = None;
        let one_path = dir.path().join("one.toml");
        std::fs::write(&one_path, one.to_toml().unwrap()).unwrap();
        let (line, code) = run("pair", &one_path, false, &lock);
        assert_eq!(code, 2);
        assert!(line.contains("has no mount_uuid"), "{line}");
    }

    /// Past the checks the clearing's own result decides the line and the
    /// exit status (0 cleared, 3 refused, 2 could not run), for a RAID-1
    /// target and, with `--leftover`, for any other.
    #[test]
    fn clear_target_exit_status_is_the_clearings_and_a_leftover_may_be_any_target() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = mount_target_config(dir.path(), &dir.path().to_string_lossy());
        let mut one = Config::load(&cfg).unwrap();
        one.targets[0].serials = vec!["SERIAL11".into()];
        let one_path = dir.path().join("one.toml");
        std::fs::write(&one_path, one.to_toml().unwrap()).unwrap();
        let (_held, lock) = handed_down_lock(dir.path());
        let seen: Clearing = Default::default();

        for (config, leftover) in [
            (&cfg, false),
            (&cfg, true),
            (&one_path, true),
            (&one_path, false),
        ] {
            for (answer, line, code) in [
                (
                    mount::ClearTarget::Cleared("fine".into()),
                    "CLEAR TARGET: OK  (fine)",
                    0,
                ),
                (
                    mount::ClearTarget::Refused("a writer".into()),
                    "CLEAR TARGET: REFUSED  (a writer)",
                    3,
                ),
                (
                    mount::ClearTarget::CannotRun("no table".into()),
                    "CLEAR TARGET: CANNOT-RUN  (no table)",
                    2,
                ),
            ] {
                seen.borrow_mut().clear();
                let got = clear_target_outcome(
                    "pair",
                    config,
                    leftover,
                    &lock,
                    &recording_clearer(&seen, answer),
                );
                assert_eq!(got, (line.to_string(), code), "{config:?} {leftover}");
                assert_eq!(*seen.borrow(), vec![("pair".to_string(), true)]);
            }
        }
    }

    /// The command itself: a configuration that cannot be read stops it at
    /// exit 2 before any lock or mount is looked at.
    #[test]
    fn cmd_clear_target_with_an_unreadable_configuration_exits_2() {
        let dir = tempfile::tempdir().unwrap();
        let code = cmd_clear_target("pair", &dir.path().join("absent.toml"), false, false);
        assert_eq!(code, 2);
    }

    // --- recovery-os clear-drive (bd DAS-Backup-Manager-eg4j.19) ----------

    #[test]
    fn clear_drive_parses_cli() {
        let cli = Cli::try_parse_from([
            "btrdasd",
            "recovery-os",
            "clear-drive",
            "--label",
            "rec",
            "--report-only",
        ])
        .unwrap();
        match cli.command {
            Commands::RecoveryOs {
                action:
                    RecoveryOsAction::ClearDrive {
                        label,
                        report_only,
                        config,
                    },
            } => {
                assert_eq!(label, "rec");
                assert!(report_only);
                assert_eq!(config, PathBuf::from(DEFAULT_CONFIG));
            }
            _ => panic!("parsed as something other than recovery-os clear-drive"),
        }
        assert!(Cli::try_parse_from(["btrdasd", "recovery-os", "clear-drive"]).is_err());
    }

    #[test]
    fn clear_drive_without_lock_fd_cannot_run_exit_2() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = mount_target_config(dir.path(), &dir.path().to_string_lossy());
        let (_held, lock) = handed_down_lock(dir.path());
        let none = CliLock {
            site: lock.site.clone(),
            delegated: None,
        };
        let refuse = |_: &Target, _: &maintenance::MaintenanceHeld| -> mount::ClearDrive {
            panic!("the clearing ran although the command could not start")
        };

        let (line, code) = clear_drive_outcome("pair", &cfg, &none, &refuse);
        assert_eq!(code, 2);
        assert!(
            line.starts_with("CLEAR DRIVE: CANNOT-RUN  (")
                && line.contains("handed down by DAS_MAINTENANCE_LOCK_FD"),
            "{line}"
        );
        let (line, code) = clear_drive_outcome("nobody", &cfg, &lock, &refuse);
        assert_eq!(code, 2);
        assert!(line.contains("no [[target]] labelled 'nobody'"), "{line}");
        let (line, code) =
            clear_drive_outcome("pair", &dir.path().join("absent.toml"), &lock, &refuse);
        assert_eq!(code, 2);
        assert!(line.contains("cannot read "), "{line}");
    }

    #[test]
    fn clear_drive_exit_status_is_the_clearings() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = mount_target_config(dir.path(), &dir.path().to_string_lossy());
        let (_held, lock) = handed_down_lock(dir.path());
        for (answer, line, code) in [
            (
                mount::ClearDrive::Cleared("fine".into()),
                "CLEAR DRIVE: OK  (fine)",
                0,
            ),
            (
                mount::ClearDrive::Refused("a writer".into()),
                "CLEAR DRIVE: REFUSED  (a writer)",
                3,
            ),
            (
                mount::ClearDrive::CannotRun("no table".into()),
                "CLEAR DRIVE: CANNOT-RUN  (no table)",
                2,
            ),
        ] {
            let seen = std::cell::RefCell::new(Vec::new());
            let clearer = |t: &Target, h: &maintenance::MaintenanceHeld| {
                seen.borrow_mut().push((t.label.clone(), h.is_delegated()));
                answer.clone()
            };
            let got = clear_drive_outcome("pair", &cfg, &lock, &clearer);
            assert_eq!(got, (line.to_string(), code));
            assert_eq!(*seen.borrow(), vec![("pair".to_string(), true)]);
        }
    }

    /// `raid accept` is root only: anyone else is refused with exit 1 before
    /// a lock or the configuration is touched. (Run as root it would take
    /// the real locks, so it does not run there.)
    #[test]
    fn cmd_raid_accept_refuses_a_user_who_is_not_root() {
        // SAFETY: geteuid(2) takes nothing and cannot fail.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let code = cmd_raid_accept("pair", &dir.path().join("c.toml"), &dir.path().join("d.db"));
        assert_eq!(code, 1);
    }

    #[test]
    fn raid_accept_prints_its_warnings_on_stderr_and_its_line_on_stdout_when_it_has_one() {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        print_raid_accept(
            "Accepted: x",
            &["WARNING: a".to_string(), "WARNING: b".to_string()],
            &mut out,
            &mut err,
        );
        assert_eq!(String::from_utf8(out).unwrap(), "Accepted: x\n");
        assert_eq!(String::from_utf8(err).unwrap(), "WARNING: a\nWARNING: b\n");
        // An error has no stdout text: nothing, not an empty line.
        let (mut out, mut err) = (Vec::new(), Vec::new());
        print_raid_accept("", &["Error: no".to_string()], &mut out, &mut err);
        assert!(out.is_empty(), "{out:?}");
        assert_eq!(String::from_utf8(err).unwrap(), "Error: no\n");
    }

    #[test]
    fn a_scrub_row_reason_says_status_outcome_errors_and_detail() {
        let mut v = ScrubTargetView::new("t");
        let word = v.status_word();
        assert_eq!(
            scrub_status_reason(&v),
            format!("{word} (outcome <none>, errors -)")
        );
        v.outcome = Some("finished".into());
        v.counters_summary = Some("csum=2".into());
        v.detail = Some("why".into());
        let word = v.status_word();
        assert_eq!(
            scrub_status_reason(&v),
            format!("{word} (outcome finished, errors csum=2; why)")
        );
    }

    /// The command's exit status is the outcome's: a configuration that cannot
    /// be read is 2, before any lock or mount is looked at.
    #[test]
    fn cmd_clear_drive_with_an_unreadable_configuration_exits_2() {
        let dir = tempfile::tempdir().unwrap();
        let code = cmd_clear_drive("pair", &dir.path().join("absent.toml"), true);
        assert_eq!(code, 2);
    }
}
