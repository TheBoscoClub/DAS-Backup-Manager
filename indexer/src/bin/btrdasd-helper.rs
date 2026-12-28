//! D-Bus helper daemon for the DAS Backup Manager.
//!
//! Provides a system D-Bus service at `org.dasbackup.Helper1` that the KDE
//! Plasma GUI (and other unprivileged clients) can call to perform privileged
//! backup operations.  Polkit authorization is checked before each method
//! invocation.
//!
//! Build: `cargo build --release --features dbus`
//! Run:   activated on-demand by D-Bus (see `org.dasbackup.Helper1.service`)

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::Mutex;
use tokio::task::JoinHandle;

use zbus::connection::Builder;
use zbus::fdo;
use zbus::object_server::SignalEmitter;
use zbus::{Connection, interface};

use buttered_dasd::backup::{self, BackupMode, BackupOptions};
use buttered_dasd::btrbk_conf;
use buttered_dasd::config::Config;
use buttered_dasd::db::Database;
use buttered_dasd::health;
use buttered_dasd::indexer;
use buttered_dasd::maintenance::{self, LockSite};
use buttered_dasd::mount;
use buttered_dasd::progress::{
    self, LogLevel, OrderedProgress, ProgressCallback, ProgressEvent, ProgressSink, SignalStage,
};
use buttered_dasd::recovery_os::{self, panel, session};
use buttered_dasd::restore;
use buttered_dasd::schedule;
use buttered_dasd::subvol;
use buttered_dasd::unit_links;

// ---------------------------------------------------------------------------
// Job tracking
// ---------------------------------------------------------------------------

/// Live jobs, keyed by id: `(task handle, the job's progress queue, owning
/// D-Bus sender, kind)`. The queue is also how a job is cancelled
/// (`OrderedProgress::cancel`). The kind (`"backup"`, `"index"`,
/// `"restore"`, [`SESSION_KIND`]) is how a second recovery-OS session is
/// refused while one runs (`session_busy`).
///
/// The sender is what makes `job_cancel` authorizable. Without it the map held
/// no notion of ownership at all, so a polkit check for
/// `org.dasbackup.backup` — a question about the CALLER, not about the JOB —
/// was the only gate, and any authorized caller could abort anyone's in-flight
/// backup or restore (bd DAS-Backup-Manager-h2s).
type JobEntry = (JoinHandle<()>, Arc<OrderedProgress>, String, &'static str);
type JobMap = Arc<Mutex<HashMap<String, JobEntry>>>;

/// Cache of IndexStats JSON keyed by DB path.  Cold COUNT(*) on a 13.7M-row
/// files table + 68M-row spans table is ~30-60s on HDD, which trips the
/// GUI's 25s D-Bus call timeout.  Stats only change when the indexer bumps
/// the DB mtime.
///
/// Strategy is **stale-while-revalidate**: index_stats always returns the
/// cached value if anything is cached, even if mtime no longer matches.  A
/// mtime mismatch triggers a background refresh that updates the cache for
/// the next call.  This way the GUI never blocks on a cold COUNT — at worst
/// it sees stats one indexer run out of date for a few seconds.
///
/// `in_flight` deduplicates concurrent background refreshes so we don't
/// run multiple expensive computes against the same DB path.
///
/// See DAS-Backup-Manager-aem.
#[derive(Clone)]
struct StatsCacheEntry {
    db_mtime_nanos: i128,
    db_size_bytes: u64,
    json: String,
}
type StatsCache = Arc<Mutex<HashMap<String, StatsCacheEntry>>>;
type StatsRefreshSet = Arc<Mutex<std::collections::HashSet<String>>>;

/// Generate a unique job ID.
fn new_job_id() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock before UNIX epoch")
        .as_nanos();
    format!("job-{ts}")
}

// ---------------------------------------------------------------------------
// D-Bus progress bridge
// ---------------------------------------------------------------------------

/// Delivers a job's progress events as D-Bus signals. Only the emission is
/// here: the ordering — one queue per job, drained by one thread, ending with
/// exactly one `JobFinished` — is `progress::OrderedProgress`, in the library
/// where it is tested (bd DAS-Backup-Manager-6bp).
struct DbusSink {
    conn: Connection,
    job_id: String,
    runtime: tokio::runtime::Handle,
    stage: SignalStage,
}

impl ProgressSink for DbusSink {
    /// Every log line, cancelled job or not: stderr is the journal, the
    /// record of what the work did after its client stopped listening.
    fn journal(&mut self, level: LogLevel, message: &str) {
        eprintln!("[{}] {message}", level.word());
    }

    fn emit(&mut self, event: ProgressEvent) {
        let conn = &self.conn;
        let job_id = self.job_id.as_str();
        let stage_name = self.stage.name_for(&event);
        let sent = self.runtime.block_on(async move {
            let iface = conn
                .object_server()
                .interface::<_, HelperInterface>("/org/dasbackup/Helper1")
                .await?;
            let ctxt = iface.signal_emitter();
            match event {
                ProgressEvent::Stage { total_steps, .. } => {
                    // A one-step stage has nothing to count: the GUI shows it
                    // busy instead of 0% (bd DAS-Backup-Manager-iic8).
                    let percent = ProgressEvent::stage_percent(total_steps);
                    HelperInterface::job_progress(ctxt, job_id, &stage_name, percent, "").await
                }
                ProgressEvent::Progress {
                    current,
                    total,
                    message,
                } => {
                    let percent = ProgressEvent::percent(current, total);
                    // The stage the job is in, not a fixed word: an attended
                    // session's wait stage must survive its percentage (bd 343p).
                    HelperInterface::job_progress(ctxt, job_id, &stage_name, percent, &message)
                        .await
                }
                ProgressEvent::Log { level, message } => {
                    HelperInterface::job_log(ctxt, job_id, level.word(), &message).await
                }
                ProgressEvent::Finished { success, summary } => {
                    HelperInterface::job_finished(ctxt, job_id, success, &summary).await
                }
            }
        });
        if let Err(e) = sent {
            eprintln!("btrdasd-helper: job {job_id}: signal not sent: {e}");
        }
    }
}

/// A job's progress: its events reach the GUI in order, through one queue.
fn job_progress(conn: &Connection, job_id: &str) -> Arc<OrderedProgress> {
    Arc::new(OrderedProgress::new(DbusSink {
        conn: conn.clone(),
        job_id: job_id.to_owned(),
        runtime: tokio::runtime::Handle::current(),
        stage: SignalStage::default(),
    }))
}

/// End a job: `JobFinished` goes out once, after every line the job logged.
async fn finish_job(progress: Arc<OrderedProgress>, success: bool, summary: String) {
    // `finish` waits for the queue to drain; keep that off the async workers.
    if let Err(e) = tokio::task::spawn_blocking(move || progress.finish(success, &summary)).await {
        eprintln!("btrdasd-helper: finishing a job panicked: {e}");
    }
}

/// Register and start a job: the one way every job method does it (bd
/// DAS-Backup-Manager-oz7w). The job map's lock is taken, `refuse` is asked
/// (it sees every live job as `(id, kind)`, and anything it reads of its own
/// is read under this lock), `start` builds the job's progress queue and body
/// from the new job id, the body is spawned and its entry inserted, all under
/// that one guard. The spawned task removes its own entry through the same
/// lock, so a job that ends at once cannot remove it before it is inserted,
/// and two calls cannot both pass `refuse`. Nothing awaits between the
/// check and the insert. Polkit is the caller's first step, never in here.
async fn start_job<Fut>(
    jobs: &JobMap,
    sender: String,
    kind: &'static str,
    refuse: impl FnOnce(&[(&str, &str)]) -> Option<String>,
    start: impl FnOnce(String) -> (Arc<OrderedProgress>, Fut),
) -> fdo::Result<String>
where
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let mut guard = jobs.lock().await;
    let running: Vec<(&str, &str)> = guard
        .iter()
        .map(|(id, (_, _, _, kind))| (id.as_str(), *kind))
        .collect();
    if let Some(why) = refuse(&running) {
        return Err(fdo::Error::Failed(why));
    }
    let job_id = new_job_id();
    let (cancel, body) = start(job_id.clone());
    let remover = jobs.clone();
    let jid = job_id.clone();
    let handle = tokio::spawn(async move {
        body.await;
        remover.lock().await.remove(&jid);
    });
    guard.insert(job_id.clone(), (handle, cancel, sender, kind));
    Ok(job_id)
}

// ---------------------------------------------------------------------------
// Polkit authorization
// ---------------------------------------------------------------------------

/// The steps dictionary as (key, value) pairs; a value that is not a
/// boolean becomes `None`, which `RunSteps::from_entries` refuses.
fn step_entries(map: HashMap<String, zbus::OwnedVariant>) -> Vec<(String, Option<bool>)> {
    map.into_iter()
        .map(|(key, value)| (key, bool::try_from(&value).ok()))
        .collect()
}

/// `mode` as the GUI sends it. Anything else is refused: an unknown mode
/// read as incremental would be a setting accepted and ignored.
fn parse_mode(mode: &str) -> Result<BackupMode, String> {
    match mode.to_lowercase().as_str() {
        "full" => Ok(BackupMode::Full),
        "incremental" => Ok(BackupMode::Incremental),
        other => Err(format!(
            "unknown backup mode {other:?} — refused (full or incremental)"
        )),
    }
}

/// Check Polkit authorization for the caller of a D-Bus method.
///
/// Calls `org.freedesktop.PolicyKit1.Authority.CheckAuthorization` with the
/// caller's bus name as the subject.  Returns `Ok(())` if authorized, or an
/// `fdo::Error::AccessDenied` otherwise.
async fn check_polkit(conn: &Connection, sender: &str, action_id: &str) -> Result<(), fdo::Error> {
    // Subject: ("system-bus-name", { "name" => sender })
    let subject_kind = "system-bus-name";
    let subject_details: HashMap<&str, zbus::Variant<'_>> =
        HashMap::from([("name", zbus::Variant::from(sender))]);

    // Empty details dict for the action.
    let details: HashMap<&str, &str> = HashMap::new();

    // flags = 1 -> AllowUserInteraction (show polkit dialog if needed)
    let flags: u32 = 1;
    // cancellation_id: empty string (no cancellation support)
    let cancel_id = "";

    let reply = conn
        .call_method(
            Some("org.freedesktop.PolicyKit1"),
            "/org/freedesktop/PolicyKit1/Authority",
            Some("org.freedesktop.PolicyKit1.Authority"),
            "CheckAuthorization",
            &(
                (subject_kind, subject_details),
                action_id,
                details,
                flags,
                cancel_id,
            ),
        )
        .await
        .map_err(|e| fdo::Error::Failed(format!("Polkit CheckAuthorization call failed: {e}")))?;

    // The reply body is (is_authorized: bool, is_challenge: bool, details: dict).
    let body = reply.body();
    let (is_authorized, _is_challenge, _details): (bool, bool, HashMap<String, String>) = body
        .deserialize()
        .map_err(|e| fdo::Error::Failed(format!("Cannot parse polkit reply: {e}")))?;

    if is_authorized {
        Ok(())
    } else {
        Err(fdo::Error::AccessDenied(format!(
            "Polkit denied action '{action_id}' for caller '{sender}'"
        )))
    }
}

// ---------------------------------------------------------------------------
// Helper: load/save config with error mapping
// ---------------------------------------------------------------------------

/// The one configuration file this daemon will read or write.
///
/// Every `#[interface]` method used to take a `config_path: &str` from the
/// caller and pass it straight to `Config::load`/`save` as root. Polkit
/// authorizes the ACTION (`org.dasbackup.config`), never the PATH, so
/// `org.dasbackup.config.read` — which the installed policy grants to any
/// active session with no prompt, so the GUI can list sources on startup —
/// doubled as a root-privileged read of any TOML-parseable file on the system,
/// and the mutating actions doubled as a root-privileged overwrite
/// (bd DAS-Backup-Manager-wd7).
///
/// The parameter was never load-bearing: the only client, the Plasma GUI,
/// hardcoded this exact string at both of its call sites.
const CANONICAL_CONFIG: &str = "/etc/das-backup/config.toml";

fn load_config() -> Result<Config, fdo::Error> {
    Config::load(Path::new(CANONICAL_CONFIG))
        .map_err(|e| fdo::Error::Failed(format!("Failed to load config '{CANONICAL_CONFIG}': {e}")))
}

/// Save the config and regenerate `btrbk.conf` from it, or change neither —
/// the same function the CLI's `subvol` commands use. Saving `config.toml`
/// alone left an added entry out of `btrbk.conf`, so it was not backed up.
fn save_config(config: &Config) -> Result<(), fdo::Error> {
    btrbk_conf::save_config_and_btrbk_conf(config, Path::new(CANONICAL_CONFIG))
        .map_err(|e| fdo::Error::Failed(format!("Config not saved: {e}")))
}

/// [`save_config`] for the GUI editor's whole text: written as typed, its
/// comments and unknown keys kept, and btrbk.conf regenerated from it.
fn save_config_text(text: &str) -> Result<(), fdo::Error> {
    btrbk_conf::save_config_text_and_btrbk_conf(text, Path::new(CANONICAL_CONFIG))
        .map_err(|e| fdo::Error::Failed(format!("Config not saved: {e}")))
}

/// What `ConfigCheck` returns for `text`: its unknown-key warnings as a JSON
/// array of strings; not TOML is an error saying so.
fn config_check_json(text: &str) -> Result<String, fdo::Error> {
    buttered_dasd::config::unknown_key_warnings(text)
        .map(|w| serde_json::Value::from(w).to_string())
        .map_err(|e| fdo::Error::Failed(format!("Invalid TOML: {e}")))
}

/// What `ConfigGet` returns: the file's text as it is.
fn config_text_at(path: &Path) -> Result<String, fdo::Error> {
    std::fs::read_to_string(path)
        .map_err(|e| fdo::Error::Failed(format!("Failed to read config '{}': {e}", path.display())))
}

/// The polkit actions of `ScrubPause` and `ScrubResume` (bd
/// DAS-Backup-Manager-su1b.18): one each, `auth_admin_keep` for an active
/// session, like the other maintenance actions.
const SCRUB_PAUSE_ACTION: &str = "org.dasbackup.scrub.pause";
const SCRUB_RESUME_ACTION: &str = "org.dasbackup.scrub.resume";

/// The uid of the process behind `sender`, from the bus.
async fn caller_uid(conn: &Connection, sender: &str) -> fdo::Result<u32> {
    let no_uid = |e: String| fdo::Error::Failed(format!("Cannot name the caller's uid: {e}"));
    let bus_name = zbus::names::BusName::try_from(sender).map_err(|e| no_uid(e.to_string()))?;
    fdo::DBusProxy::new(conn)
        .await
        .map_err(|e| no_uid(e.to_string()))?
        .get_connection_unix_user(bus_name)
        .await
        .map_err(|e| no_uid(e.to_string()))
}

/// Who a pause asked for through the GUI is recorded under: a person, as the
/// command line records `SUDO_USER`. The bus address alone names nobody once
/// the caller has left the bus.
fn pause_requester(sender: &str, uid: Option<u32>, user: Option<&str>) -> String {
    let who = match (user, uid) {
        (Some(user), _) => user.to_string(),
        (None, Some(uid)) => format!("uid {uid}"),
        (None, None) => sender.to_string(),
    };
    format!(
        "btrdasd-helper ScrubPause pid {}, by {who}",
        std::process::id()
    )
}

/// The account name of `uid`, `None` when there is none or `id` cannot run.
fn user_name(uid: u32) -> Option<String> {
    let out = std::process::Command::new("id")
        .args(["-nu", "--", &uid.to_string()])
        .output()
        .ok()?;
    let name = String::from_utf8(out.stdout).ok()?.trim().to_string();
    (out.status.success() && !name.is_empty()).then_some(name)
}

/// `btrdasd scrub pause` for the GUI: the library call and the text the
/// dialog shows. Informational outcomes are `Ok`; a pass that did not end
/// within `bound`, or a failure, is an error (the request file stays, as on
/// the command line).
fn scrub_pause_text(
    paths: &buttered_dasd::scrub::PausePaths,
    by: &str,
    bound: std::time::Duration,
    poll: std::time::Duration,
) -> fdo::Result<String> {
    use buttered_dasd::scrub::{PauseOutcome, pause_pass_at};
    match pause_pass_at(paths, by, bound, poll) {
        Ok(PauseOutcome::NotRunning) => Ok("No scrub pass is running; nothing to pause.".into()),
        Ok(PauseOutcome::SetupHolds(holder)) => Ok(format!(
            "{} is held by {holder}, not a scrub pass; nothing to pause.",
            paths.singleton.display()
        )),
        Ok(PauseOutcome::Paused(labels)) => Ok(format!(
            "Scrub paused: {}. The pass has ended and the unit is not failed; Resume scrub \
             continues it. Until then a pass that starts does not run.",
            labels.join(", ")
        )),
        Ok(PauseOutcome::EndedUnpaused) => Ok(
            "The scrub pass ended before it could pause (it finished): nothing is paused.".into(),
        ),
        Ok(PauseOutcome::NoAnswer(holder)) => Err(fdo::Error::Failed(format!(
            "The scrub pass ({holder}) did not end within {} s. The pause request {} stays: \
             the pass pauses at its next look. Nothing was killed.",
            bound.as_secs(),
            paths.request.display()
        ))),
        Err(e) => Err(fdo::Error::Failed(e.to_string())),
    }
}

/// `btrdasd scrub resume` for the GUI: refuses while a pass runs, else lifts
/// the pause and `start`s the pass.
fn scrub_resume_text(
    paths: &buttered_dasd::scrub::PausePaths,
    start: &dyn Fn() -> Result<(), String>,
) -> fdo::Result<String> {
    use buttered_dasd::scrub::{ResumeOutcome, resume_pass_at};
    match resume_pass_at(paths, start) {
        Ok(ResumeOutcome::AlreadyRunning(holder)) => Ok(format!(
            "{} is held by {holder}: a pass is already running; nothing changed.",
            paths.singleton.display()
        )),
        Ok(ResumeOutcome::Started { removed }) => Ok(format!(
            "{}das-scrub.service started: it resumes a filesystem whose scrub was stopped \
             part-way.",
            if removed { "Pause lifted; " } else { "" }
        )),
        Err(e) => Err(fdo::Error::Failed(e)),
    }
}

/// Start the scrub unit without waiting, as `btrdasd scrub resume` does.
fn start_scrub_unit() -> Result<(), String> {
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
}

/// Each target's capacity as measured now: only a mounted target whose usage
/// was read and is above 0 has one (an unmounted target's `total_bytes` is
/// the 0 that means "not measured", never a capacity).
fn live_totals(targets: &[health::TargetHealth]) -> std::collections::BTreeMap<String, u64> {
    targets
        .iter()
        .filter(|t| t.mounted && t.usage_known && t.total_bytes > 0)
        .map(|t| (t.label.clone(), t.total_bytes))
        .collect()
}

/// The `growth` array of the `HealthQuery` JSON: one series per label in the
/// growth log, its entries in the log's order. Each entry's `total_bytes` is
/// the line's own capacity, else the newest capacity the log records for
/// that series, else the target's capacity measured now (`live`), else
/// `null` — never 0, which reads as a full disk (bd
/// DAS-Backup-Manager-3gzs.15).
fn growth_series_json(
    points: &[health::GrowthPoint],
    live: &std::collections::BTreeMap<String, u64>,
) -> Vec<serde_json::Value> {
    let mut newest: std::collections::BTreeMap<&str, (i64, u64)> =
        std::collections::BTreeMap::new();
    for gp in points {
        if let Some(total) = gp.total_bytes {
            let slot = newest
                .entry(gp.target_label.as_str())
                .or_insert((gp.timestamp, total));
            if gp.timestamp >= slot.0 {
                *slot = (gp.timestamp, total);
            }
        }
    }
    let mut growth_map: std::collections::BTreeMap<String, Vec<serde_json::Value>> =
        std::collections::BTreeMap::new();
    for gp in points {
        let (y, m, d) = health::days_to_ymd(gp.timestamp / 86400);
        let total: Option<u64> = gp
            .total_bytes
            .or_else(|| newest.get(gp.target_label.as_str()).map(|&(_, t)| t))
            .or_else(|| live.get(&gp.target_label).copied());
        growth_map
            .entry(gp.target_label.clone())
            .or_default()
            .push(serde_json::json!({
                "date": format!("{y:04}-{m:02}-{d:02}"),
                "used_bytes": gp.used_bytes,
                "total_bytes": total,
            }));
    }
    growth_map
        .into_iter()
        .map(|(label, entries)| serde_json::json!({"label": label, "entries": entries}))
        .collect()
}

/// The `scrub` object of one target in the `HealthQuery` JSON. A target
/// paused by hand also carries when and by whom (bd
/// DAS-Backup-Manager-su1b.18), else `null` and `""`.
fn scrub_health_json(s: &health::ScrubHealth) -> serde_json::Value {
    let status = match s.status {
        health::ScrubHealthStatus::NotApplicable => "not_applicable",
        health::ScrubHealthStatus::NeverScrubbed => "never_scrubbed",
        health::ScrubHealthStatus::Unresolved => "unresolved",
        health::ScrubHealthStatus::Ok => "ok",
        health::ScrubHealthStatus::Warn => "warn",
        health::ScrubHealthStatus::Fail => "fail",
    };
    let (since, by) = match &s.paused {
        Some((since, by)) => (*since, by.as_str()),
        None => (None, ""),
    };
    serde_json::json!({
        "status": status,
        "age_days": s.age_days,
        "last_outcome": s.last_outcome,
        "last_ok": s.last_ok,
        "error_total": s.error_total,
        "last_success_epoch": s.last_success_epoch,
        "paused_since_epoch": since,
        "paused_by": by,
    })
}

/// Run a read-modify-write of `config.toml`/`btrbk.conf` under the backup
/// singleton (`/run/das-backup.lock`), as setup and every backup run do, so a
/// GUI edit cannot interleave with them and be lost or lose theirs (bd
/// DAS-Backup-Manager-lxw). Never waits: while a backup or setup holds it the
/// call is refused with a message the GUI shows as it is, and nothing is
/// written. Every method that saves the config goes through here.
/// The polkit action of `RaidAcceptPreview` and `RaidAccept` (bd
/// DAS-Backup-Manager-su1b.11): `auth_admin`, never kept.
const RAID_ACCEPT_ACTION: &str = "org.dasbackup.raid.accept";

/// The maintenance lock for a `raid accept` call, without waiting: held by a
/// backup, scrub or another job is a refusal, nothing changed.
fn raid_accept_maintenance(job: &str) -> fdo::Result<maintenance::MaintenanceHeld> {
    let path = Path::new(buttered_dasd::scrub::MAINTENANCE_LOCK_PATH);
    match maintenance::MaintenanceHeld::try_acquire_at(path, job) {
        Ok(Some(held)) => Ok(held),
        Ok(None) => Err(fdo::Error::Failed(format!(
            "Not accepted, nothing changed: {} holds {}",
            maintenance::holder_of(path),
            path.display()
        ))),
        Err(e) => Err(fdo::Error::Failed(e.to_string())),
    }
}

fn edit_config<T>(edit: impl FnOnce() -> fdo::Result<T>) -> fdo::Result<T> {
    edit_config_at(Path::new(backup::BACKUP_LOCK_PATH), edit)
}

fn edit_config_at<T>(lock: &Path, edit: impl FnOnce() -> fdo::Result<T>) -> fdo::Result<T> {
    match btrbk_conf::edit_config_under_backup_lock(lock, edit) {
        Ok(btrbk_conf::ConfigEdit::Done(result)) => result,
        Ok(btrbk_conf::ConfigEdit::Busy(why)) => Err(fdo::Error::Failed(why)),
        Err(e) => Err(fdo::Error::Failed(format!(
            "Not saved, nothing changed: cannot take {}: {e}",
            lock.display()
        ))),
    }
}

/// The one index database this daemon will open.
///
/// Every `Index*` method used to take the database path from the caller and
/// hand it to `Database::open` as root. That is not a read: `Connection::open`
/// creates the file when absent, `journal_mode=wal` creates `-wal`/`-shm`
/// sidecars beside it, and `execute_batch(SCHEMA_SQL)` + `migrate()` then write
/// into it. So the six read methods were a root file-create-and-write at a
/// caller-chosen path, and pointed at an existing SQLite database anywhere on
/// the host they would open and MIGRATE it.
///
/// Polkit authorizes the ACTION, never the PATH — and `org.dasbackup.index.read`
/// is `allow_active=yes`, so this needed no authentication prompt at all
/// (bd DAS-Backup-Manager-gko). Same defect as the caller-supplied config path
/// fixed in bd DAS-Backup-Manager-wd7, one indirection further out.
///
/// Resolved from the canonical config rather than a constant so an
/// administrator can still relocate the index — by editing a root-owned file,
/// which is a privilege they already hold.
fn canonical_db_path() -> Result<String, fdo::Error> {
    Ok(load_config()?.general.db_path)
}

// ---------------------------------------------------------------------------
// Recovery-OS sessions (bd DAS-Backup-Manager-8249 stage 2)
// ---------------------------------------------------------------------------

/// The `JobMap` kind of a `RecoveryOsSession` job.
const SESSION_KIND: &str = "recovery-os-session";

/// The `JobMap` kind of a `RecoveryOsRecord` job (bd DAS-Backup-Manager-5j2x).
const RECORD_KIND: &str = "recovery-os-record";

/// The scheduled-session services a session must not overlap: one per
/// `role = "mirror"` target, and the one that runs both.
fn update_unit_names(cfg: &Config) -> Vec<String> {
    cfg.targets
        .iter()
        .filter(|t| t.role == buttered_dasd::config::TargetRole::Mirror)
        .map(|t| {
            format!(
                "{}.service",
                panel::unit_base(std::slice::from_ref(&t.label))
            )
        })
        .chain(std::iter::once(format!(
            "{}both.service",
            panel::UNIT_PREFIX
        )))
        .collect()
}

/// Why a new session must not start, naming what already runs: a session
/// job (`jobs` are `(id, kind)`), or a scheduled-session service whose
/// `ActiveState` (`units` are `(unit, state)`) is anything but `inactive` or
/// `failed`. `None`: nothing in the way.
fn session_busy(jobs: &[(&str, &str)], units: &[(&str, &str)]) -> Option<String> {
    if let Some((id, _)) = jobs.iter().find(|(_, kind)| *kind == SESSION_KIND) {
        return Some(format!(
            "a recovery-OS session is already running as job {id}"
        ));
    }
    // A record job has a recovery drive mounted: no session may take it, and
    // no second record may mount it again.
    if let Some((id, _)) = jobs.iter().find(|(_, kind)| *kind == RECORD_KIND) {
        return Some(format!(
            "a recovery-OS record is already running as job {id}"
        ));
    }
    units
        .iter()
        .find(|(_, state)| !matches!(*state, "inactive" | "failed"))
        .map(|(unit, state)| {
            format!("a scheduled recovery-OS session is running: {unit} ({state})")
        })
}

/// Why `session-end` must not run now: any live session job, whichever drive
/// it holds (a pair job holds both). The script's own `session-end` refuses
/// only a domain that is not shut off and skips its lock while the session's
/// holder lives — and a running session spends time shut off with its holder
/// alive (before start, and while giving the disk back), so ending it then
/// would pull the disk, guard and holder from under the running script.
///
/// A running scheduled-session service (`units`, as for [`session_busy`])
/// refuses it too, naming the unit: its session holds a drive just the same,
/// with its holder alive.
fn session_end_busy(jobs: &[(&str, &str)], units: &[(&str, &str)]) -> Option<String> {
    session_busy(jobs, units)
}

/// Why a `RecoveryOsRecord` or a `RecoveryOsSession` must not start (bd
/// DAS-Backup-Manager-5j2x, -1ley): whatever keeps a session from
/// starting ([`session_busy`]: a session or record job, a scheduled session
/// service), or a `RecoveryOsSessionEnd` in flight (`ends_in_flight`, the
/// number of [`SessionEndGuard`]s alive). A session end is not a job, and the
/// disk it gives back must not be mounted under a record.
fn record_busy(
    jobs: &[(&str, &str)],
    units: &[(&str, &str)],
    ends_in_flight: usize,
) -> Option<String> {
    session_busy(jobs, units).or_else(|| {
        (ends_in_flight > 0).then(|| "a recovery-OS session is being ended".to_string())
    })
}

/// A `RecoveryOsSessionEnd` that is running, counted so that a
/// `RecoveryOsRecord` can see it. Made while the job map's lock is held by the
/// check that found nothing in the way; the count goes down when it is dropped.
struct SessionEndGuard(Arc<std::sync::atomic::AtomicUsize>);

impl SessionEndGuard {
    fn begin(count: &Arc<std::sync::atomic::AtomicUsize>) -> Self {
        count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Self(count.clone())
    }
}

impl Drop for SessionEndGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// The polkit action `JobCancel` checks for a job of `kind`: the one that
/// authorized starting it.
fn cancel_action(kind: &str) -> &'static str {
    if kind == SESSION_KIND || kind == RECORD_KIND {
        "org.dasbackup.recovery-os"
    } else {
        "org.dasbackup.backup"
    }
}

/// Each unit's `ActiveState`, from `systemctl show -P ActiveState`. A
/// systemctl that cannot answer is an error, never "inactive": a session
/// started over a running scheduled one would contend for its drive.
fn read_active_states(units: &[String]) -> Result<Vec<(String, String)>, String> {
    units
        .iter()
        .map(|unit| {
            let out = std::process::Command::new("systemctl")
                .args(["show", "-P", "ActiveState", unit])
                .env("LC_ALL", "C")
                .output()
                .map_err(|e| format!("Cannot ask systemctl for {unit}'s state: {e}"))?;
            let state = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !out.status.success() || state.is_empty() {
                return Err(format!(
                    "Cannot read {unit}'s state from systemctl ({}): {}",
                    out.status,
                    String::from_utf8_lossy(&out.stderr).trim()
                ));
            }
            Ok((unit.clone(), state))
        })
        .collect()
}

/// What a script run that failed said: its stderr, else its stdout, else
/// its exit status.
fn script_failure(out: &std::process::Output) -> String {
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
    if !stderr.is_empty() {
        return stderr;
    }
    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if !stdout.is_empty() {
        return stdout;
    }
    format!("{} ended with {}", session::SCRIPT, out.status)
}

/// `recovery-os-vm.sh clean-runs <label>`: its stdout is the count and
/// nothing else. Anything else is an error, never 0.
fn clean_runs_from(out: &std::process::Output) -> Result<u32, String> {
    if !out.status.success() {
        return Err(script_failure(out));
    }
    let text = String::from_utf8_lossy(&out.stdout);
    text.trim()
        .parse::<u32>()
        .map_err(|e| format!("The clean-run count {:?} is not a number: {e}", text.trim()))
}

/// `recovery-os-vm.sh history <label>`: one JSON object per line. A line
/// that does not parse fails the whole read, never a shorter list.
fn history_from(out: &std::process::Output) -> Result<Vec<serde_json::Value>, String> {
    if !out.status.success() {
        return Err(script_failure(out));
    }
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .enumerate()
        .map(|(n, line)| {
            serde_json::from_str(line)
                .map_err(|e| format!("History line {} is not JSON: {e}", n + 1))
        })
        .collect()
}

/// `recovery-os-vm.sh console-socket <label> <uid>`: on success its stdout
/// is exactly one absolute path; on failure its refusal is the error.
fn console_path_from(out: &std::process::Output) -> Result<String, String> {
    if !out.status.success() {
        return Err(script_failure(out));
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let lines: Vec<&str> = text.lines().collect();
    match lines.as_slice() {
        [path] if path.starts_with('/') => Ok((*path).to_string()),
        _ => Err(format!(
            "The console socket was not named: the script printed {:?}",
            text.trim()
        )),
    }
}

/// The last `n` lines of `text`, in order, joined by `\n`.
fn last_lines(text: &str, n: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    lines[lines.len().saturating_sub(n)..].join("\n")
}

/// `recovery-os-vm.sh <args>` with stdout and stderr separate.
fn run_script(script: &Path, args: &[&str]) -> Result<std::process::Output, String> {
    let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
    session::script_command(script, &args)
        .output()
        .map_err(|e| format!("Cannot run {}: {e}", script.display()))
}

/// `recovery-os-vm.sh <args>` with stdout and stderr on one pipe, so its
/// lines keep the order the script wrote them in.
fn run_script_merged(
    script: &Path,
    args: &[String],
) -> Result<(std::process::ExitStatus, String), String> {
    use std::io::Read;
    let cannot = |e: std::io::Error| format!("Cannot run {}: {e}", script.display());
    let (mut reader, writer) = std::io::pipe().map_err(cannot)?;
    let mut child = {
        // The command holds both write ends; it goes out of scope here so
        // the read below sees end-of-file when the script exits.
        let mut cmd = session::script_command(script, args);
        cmd.stdout(writer.try_clone().map_err(cannot)?)
            .stderr(writer);
        cmd.spawn().map_err(cannot)?
    };
    let mut buf = Vec::new();
    let read = reader.read_to_end(&mut buf);
    let status = child.wait().map_err(cannot)?;
    read.map_err(cannot)?;
    Ok((status, String::from_utf8_lossy(&buf).into_owned()))
}

/// Whether `/proc/locks` text shows an exclusive `flock` (a `FLOCK …
/// WRITE` line, not a waiter's `->` line) on the file at
/// `dev_major:dev_minor:inode` — the kernel's own record, read without
/// taking the lock.
fn lock_held_in(proc_locks: &str, dev_major: u64, dev_minor: u64, inode: u64) -> bool {
    proc_locks.lines().any(|line| {
        let words: Vec<&str> = line.split_whitespace().collect();
        let [_, kind, _, access, _, file, ..] = words.as_slice() else {
            return false;
        };
        if *kind != "FLOCK" || *access != "WRITE" {
            return false;
        }
        let mut ids = file.split(':');
        let (Some(maj), Some(min), Some(ino), None) =
            (ids.next(), ids.next(), ids.next(), ids.next())
        else {
            return false;
        };
        u64::from_str_radix(maj, 16) == Ok(dev_major)
            && u64::from_str_radix(min, 16) == Ok(dev_minor)
            && ino.parse::<u64>() == Ok(inode)
    })
}

/// A `st_dev` split as Linux encodes it (`major(3)`, `minor(3)`).
fn dev_major_minor(dev: u64) -> (u64, u64) {
    let major = ((dev >> 8) & 0xfff) | ((dev >> 32) & !0xfff);
    let minor = (dev & 0xff) | ((dev >> 12) & !0xff);
    (major, minor)
}

/// Who holds the lock file at `path`, by the kernel's record in
/// `proc_locks`: `None` when no exclusive flock is on it (or the file does
/// not exist, so nothing can hold it), its first line when one is. The probe
/// never takes the lock, so a doctor or reconcile arriving at that moment is
/// not turned away by it. A lock that cannot be checked is
/// `Some("unknown: …")`, never "free".
///
/// The file is matched by its `st_dev` and inode against `/proc/locks`,
/// which names the device of the superblock. The two are equal on tmpfs,
/// where `/run/das-maintenance.lock` lives; on a btrfs subvolume `st_dev` is
/// an anonymous per-subvolume device and nothing would ever match — every
/// lock would read free. Use it for a lock file on such a filesystem only
/// after making the match by the superblock's device.
fn lock_holder_at(path: &Path, proc_locks: &Path) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let meta = match std::fs::metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => {
            return Some(format!(
                "unknown: the maintenance lock {} cannot be examined: {e}",
                path.display()
            ));
        }
    };
    let locks = match std::fs::read_to_string(proc_locks) {
        Ok(l) => l,
        Err(e) => {
            return Some(format!(
                "unknown: {} cannot be read to check the maintenance lock: {e}",
                proc_locks.display()
            ));
        }
    };
    let (major, minor) = dev_major_minor(meta.dev());
    lock_held_in(&locks, major, minor, meta.ino()).then(|| maintenance::holder_of(path))
}

/// Parse a `Some("@<secs>")` timestamp of `systemctl show --timestamp=unix`:
/// empty, `n/a` or `0` is no reading; anything else is an error.
fn unix_stamp(key: &str, value: Option<&str>) -> Result<Option<i64>, String> {
    match value.map(str::trim) {
        None | Some("" | "n/a" | "0") => Ok(None),
        Some(v) => v
            .strip_prefix('@')
            .and_then(|n| n.parse::<i64>().ok())
            .map(Some)
            .ok_or_else(|| format!("systemctl gave {key}={v}, not a @<seconds> timestamp")),
    }
}

/// [`panel::UnitFacts`] from `systemctl show --timestamp=unix -p LoadState,
/// ActiveState,NextElapseUSecRealtime,LastTriggerUSec,Result,ExecMainStatus,
/// ExecMainStartTimestamp,ExecMainExitTimestamp`. `LoadState=not-found` is a unit that does not
/// exist; no `LoadState` or `ActiveState`, or a timestamp that does not
/// parse, is an error, never default facts. `ExecMainStatus` of a run that
/// never started is no reading, not 0. The unit file's values and the
/// journal are added by others.
fn unit_facts_from(show: &str) -> Result<panel::UnitFacts, String> {
    let props: HashMap<&str, &str> = show.lines().filter_map(|l| l.split_once('=')).collect();
    let load = props
        .get("LoadState")
        .filter(|v| !v.is_empty())
        .ok_or("systemctl show gave no LoadState")?;
    let active = props
        .get("ActiveState")
        .filter(|v| !v.is_empty())
        .ok_or("systemctl show gave no ActiveState")?;
    let started = unix_stamp(
        "ExecMainStartTimestamp",
        props.get("ExecMainStartTimestamp").copied(),
    )?;
    let status = match props.get("ExecMainStatus") {
        Some(v) if started.is_some() => Some(
            v.parse::<i32>()
                .map_err(|e| format!("systemctl gave ExecMainStatus={v}: {e}"))?,
        ),
        _ => None,
    };
    Ok(panel::UnitFacts {
        exists: *load != "not-found",
        active_state: active.to_string(),
        next_elapse_epoch: unix_stamp(
            "NextElapseUSecRealtime",
            props.get("NextElapseUSecRealtime").copied(),
        )?,
        last_trigger_epoch: unix_stamp("LastTriggerUSec", props.get("LastTriggerUSec").copied())?,
        result: props
            .get("Result")
            .filter(|v| !v.is_empty())
            .map(|v| v.to_string()),
        exec_main_status: status,
        exec_main_start_epoch: started,
        exec_main_exit_epoch: unix_stamp(
            "ExecMainExitTimestamp",
            props.get("ExecMainExitTimestamp").copied(),
        )?,
        ..Default::default()
    })
}

/// The last `<key>=` value in a unit file's text.
fn unit_file_value(text: &str, key: &str) -> Option<String> {
    text.lines()
        .filter_map(|l| l.trim().strip_prefix(key)?.strip_prefix('='))
        .next_back()
        .map(|v| v.trim().to_string())
}

/// `systemctl <args>`: `Err` carries its stderr.
type Systemctl<'a> = &'a dyn Fn(&[&str]) -> Result<(), String>;

/// A unit's `ActiveState`; `Err` when systemd cannot say.
type ServiceState<'a> = &'a dyn Fn(&str) -> Result<String, String>;

/// Refuse to set or clear a schedule while its service is running — its
/// one-shot timer fired and the session is under way. Both end by disabling
/// the pair (a failed set undoes itself that way), which removes the
/// service's link; a linked unit whose link goes at a reload while it is
/// active is left `failed`, and a supervisor restarting a failed session
/// unit would start a session nobody asked for (bd
/// DAS-Backup-Manager-5237.7). `InvalidArgs`, before anything is written or
/// asked of systemd; nothing is armed then, since the timer has fired. A
/// state systemd cannot give is `Failed`, never "not running".
fn refuse_running_session(
    base: &str,
    clearing: bool,
    service_state: ServiceState,
) -> fdo::Result<()> {
    let service = format!("{base}.service");
    match service_state(&service)
        .map_err(fdo::Error::Failed)?
        .as_str()
    {
        "inactive" | "failed" => Ok(()),
        state => Err(fdo::Error::InvalidArgs(format!(
            "{service} is {state}: a session from this schedule is running; {} when it has ended",
            if clearing {
                "clear the schedule"
            } else {
                "set it again"
            }
        ))),
    }
}

/// The real [`ServiceState`] ([`read_active_states`]).
fn system_service_state(unit: &str) -> Result<String, String> {
    read_active_states(&[unit.to_string()])?
        .pop()
        .map(|(_, state)| state)
        .ok_or_else(|| format!("Cannot read {unit}'s state from systemctl"))
}

/// The real `systemctl`, its stderr kept for the error.
fn system_systemctl(args: &[&str]) -> Result<(), String> {
    let out = std::process::Command::new("systemctl")
        .args(args)
        .env("LC_ALL", "C")
        .output()
        .map_err(|e| format!("Cannot run systemctl {}: {e}", args.join(" ")))?;
    if out.status.success() {
        return Ok(());
    }
    Err(format!(
        "systemctl {} failed ({}): {}",
        args.join(" "),
        out.status,
        String::from_utf8_lossy(&out.stderr).trim()
    ))
}

/// Seconds since the epoch; a clock before 1970 is an error, never 0.
fn now_epoch() -> Result<i64, String> {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .map_err(|e| format!("The system clock reads before 1970: {e}"))
}

/// The journal line for one `RecoveryOsScheduleSet` call: who asked, for
/// which drives, and what was written, cleared or refused (bd
/// DAS-Backup-Manager-3gzs.3).
fn schedule_write_line(
    who: &str,
    labels: &[String],
    at_epoch: i64,
    mode: Option<&str>,
    result: Result<&str, String>,
) -> String {
    // Every caller-supplied value is escaped: a label with a newline must not
    // forge a second journal line (it is logged before validation, a
    // refusal included).
    let esc = |v: &str| v.escape_debug().to_string();
    let drives = labels.iter().map(|l| esc(l)).collect::<Vec<_>>().join(" ");
    let who = esc(who);
    let what = if at_epoch == 0 {
        "clear".to_string()
    } else {
        format!(
            "set for {at_epoch} (epoch seconds){}",
            mode.map(|m| format!(", mode {}", esc(m)))
                .unwrap_or_default()
        )
    };
    match result {
        Ok(unit) => format!(
            "[info] recovery-OS schedule {what} of {drives} by {who}: done, {}",
            esc(unit)
        ),
        Err(e) => format!(
            "[warn] recovery-OS schedule {what} of {drives} by {who}: not done: {}",
            esc(&e)
        ),
    }
}

/// One at a time: two `RecoveryOsScheduleSet` calls must not interleave
/// their writes, reloads and removals.
static SCHEDULE_WRITE: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// The schedule unit bases (`das-recovery-os-update-<x>`) whose timer is in
/// the units directory or stands in systemd's directory (a file there, or the
/// link to the one in the units directory), sorted, each once. A missing
/// directory has none; one that exists and cannot be listed is an error,
/// never "none".
fn existing_schedule_bases(dirs: &unit_links::UnitDirs<'_>) -> Result<Vec<String>, String> {
    let mut bases = std::collections::BTreeSet::new();
    for dir in [dirs.units, dirs.systemd] {
        let entries = match std::fs::read_dir(dir) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("Cannot list {}: {e}", dir.display())),
        };
        for entry in entries {
            let entry = entry.map_err(|e| format!("Cannot list {}: {e}", dir.display()))?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if let Some(base) = name.strip_suffix(".timer")
                && base.starts_with(panel::UNIT_PREFIX)
            {
                bases.insert(base.to_string());
            }
        }
    }
    Ok(bases.into_iter().collect())
}

/// The base of an orphaned schedule a clear names (bd DAS-Backup-Manager-epmw):
/// `Some` when `labels` is exactly one label that is no configured target
/// and whose timer exists among `existing` (so only a name that is already
/// a `das-recovery-os-update-*` timer is ever acted on); `None` when the
/// normal, config-validated clear applies (a configured label, or not one
/// label); `InvalidArgs` for a label that is not one safe unit-name
/// component (letters, digits, `.`, `_`, `-`, never `both`) or has no timer.
fn orphan_clear_base(
    configured: &[String],
    labels: &[String],
    existing: &[String],
) -> fdo::Result<Option<String>> {
    let [label] = labels else { return Ok(None) };
    if configured.contains(label) {
        return Ok(None);
    }
    let safe = label != "both"
        && !label.is_empty()
        && label
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    let base = format!("{}{label}", panel::UNIT_PREFIX);
    if safe && !label.contains("..") && existing.contains(&base) {
        Ok(Some(base))
    } else {
        Err(fdo::Error::InvalidArgs(format!(
            "{label:?} is not in the configuration and no {base}.timer exists"
        )))
    }
}

/// The two unit names of a schedule, service first.
fn schedule_unit_names(base: &str) -> [String; 2] {
    [format!("{base}.service"), format!("{base}.timer")]
}

/// Remove both units of the schedule `base` ([`unit_links::remove_files`]):
/// each one's file and its link (or old regular file) at systemd's name; one
/// already gone is fine. Returns what could not be removed.
fn remove_schedule_files(dirs: &unit_links::UnitDirs<'_>, base: &str) -> Vec<String> {
    schedule_unit_names(base)
        .iter()
        .filter_map(|name| unit_links::remove_files(dirs, name).err())
        .collect()
}

/// Refuse a schedule whose units cannot be placed, before anything is
/// written or asked of systemd. A masked unit is a link to /dev/null and
/// `fsutil::write_atomic_mode` writes through a link, so as root it would
/// replace /dev/null with a regular file; any link at systemd's name that is
/// not this unit's own is never written through, never removed. The unit's
/// own link is the normal state and a regular file there is a schedule an
/// older version wrote, which becomes the link: neither is refused.
/// `InvalidArgs`; a path that cannot be examined is `Failed`. The refusal
/// names the way out: unmask, then set again or clear (`clearing`: the clear
/// itself was refused, so never "clear the schedule first"). A clear needs
/// only that the names are the unit's own or old files; a set also that the
/// unit's file may be written.
fn refuse_symlinked_units(
    dirs: &unit_links::UnitDirs<'_>,
    base: &str,
    clearing: bool,
) -> fdo::Result<()> {
    for name in schedule_unit_names(base) {
        let checked = if clearing {
            unit_links::slot(dirs, &name).map(|_| ())
        } else {
            unit_links::placeable(dirs, &name)
        };
        if let Err(e) = checked {
            let then = if clearing {
                "then clear the schedule"
            } else {
                "then set the schedule again or clear it"
            };
            return Err(if e.starts_with("cannot examine") {
                fdo::Error::Failed(e)
            } else {
                fdo::Error::InvalidArgs(format!("{e}; {then}"))
            });
        }
    }
    Ok(())
}

/// `systemctl <args>` where a unit systemd does not have ("not loaded",
/// "does not exist") is already what `stop` or `disable` asks for.
fn tolerant(args: &[&str], systemctl: Systemctl) -> Result<(), String> {
    match systemctl(args) {
        Err(e) if !(e.contains("not loaded") || e.contains("does not exist")) => Err(e),
        _ => Ok(()),
    }
}

/// `systemctl stop <base>.timer` ([`tolerant`]).
fn stop_timer(base: &str, systemctl: Systemctl) -> Result<(), String> {
    tolerant(&["stop", &format!("{base}.timer")], systemctl)
}

/// The timer's install link and both units' own links, gone in one call
/// without a reload (`unit_links` documents why: never `disable --now`, and
/// the service's link would dangle if only the timer were disabled).
/// Called after the stop, before the files are removed ([`tolerant`]).
fn disable_pair(base: &str, systemctl: Systemctl) -> Result<(), String> {
    let [service, timer] = schedule_unit_names(base);
    tolerant(&["--no-reload", "disable", &timer, &service], systemctl)
}

/// Write the schedule's service and timer into the units directory (mode
/// 0644, systemd's name for each the link to it, [`unit_links::place`]),
/// reload systemd, enable the timer (its install link) and restart it — restart arms it in
/// every state; an elapsed one-shot timer stays elapsed through a reload,
/// and `enable --now` does nothing to an active unit. A unit file that is a
/// link that is not the unit's own is refused first
/// ([`refuse_symlinked_units`]); a regular file there, a schedule an older
/// version wrote, becomes the link.
///
/// Any failure after that stops the timer, disables the pair (an enable that
/// succeeded left an install link), THEN removes both files and reloads, so no half-installed pair is left and no timer lingers loaded
/// without its files. The previous files of the same schedule are not kept:
/// a failed re-schedule drops the previous schedule, and the error says so.
/// If the stop itself fails the files stay, so what may still be armed is
/// visible, and the error says that instead.
fn schedule_install(
    dirs: &unit_links::UnitDirs<'_>,
    labels: &[String],
    at_epoch: i64,
    mode: Option<&str>,
    script: &Path,
    service_state: ServiceState,
    systemctl: Systemctl,
) -> fdo::Result<String> {
    let base = panel::unit_base(labels);
    refuse_symlinked_units(dirs, &base, false)?;
    refuse_running_session(&base, false, service_state)?;
    let undo = |why: String| -> fdo::Error {
        if let Err(e) = stop_timer(&base, systemctl) {
            return fdo::Error::Failed(format!(
                "{why}; the timer could not be stopped ({e}), so its unit files were left in place — check {base}.timer"
            ));
        }
        // An enable that succeeded left a timers.target.wants link; without
        // the disable it would dangle once the files are gone.
        let disable = disable_pair(&base, systemctl).err();
        let left = remove_schedule_files(dirs, &base);
        let reload = systemctl(&["daemon-reload"]).err();
        let mut msg = if left.is_empty() {
            format!(
                "{why}; the timer was stopped and the unit files removed: no schedule is set, and any previous schedule of {base} was dropped"
            )
        } else {
            format!(
                "{why}; the timer was stopped, but removing its unit files failed: {}; any previous schedule of {base} was dropped",
                left.join("; ")
            )
        };
        if let Some(d) = disable {
            msg.push_str(&format!(
                " (and disabling it failed: {d}; a {base}.timer link may be left in timers.target.wants)"
            ));
        }
        if let Some(r) = reload {
            msg.push_str(&format!(" (and the reload after it failed: {r})"));
        }
        fdo::Error::Failed(msg)
    };
    let write = |suffix: &str, text: String| {
        unit_links::place(dirs, &format!("{base}.{suffix}"), &text, Some(0o644))
    };
    let timer = format!("{base}.timer");
    write("service", panel::render_service(labels, mode, script)).map_err(undo)?;
    write("timer", panel::render_timer(labels, at_epoch)).map_err(undo)?;
    systemctl(&["daemon-reload"]).map_err(undo)?;
    systemctl(&["enable", &timer]).map_err(undo)?;
    systemctl(&["restart", &timer]).map_err(undo)?;
    Ok(timer)
}

/// Clear a schedule: stop its timer (also one systemd still has loaded after
/// its files went), disable the pair without a reload, remove both units'
/// files and links, reload. "Not loaded" and
/// "does not exist" are tolerated from stop and disable, nothing else. A
/// symlinked (masked) unit is refused, never removed, and so is a clear
/// while the schedule's service is running ([`refuse_running_session`]).
fn schedule_clear(
    dirs: &unit_links::UnitDirs<'_>,
    base: &str,
    service_state: ServiceState,
    systemctl: Systemctl,
) -> fdo::Result<String> {
    refuse_symlinked_units(dirs, base, true)?;
    refuse_running_session(base, true, service_state)?;
    stop_timer(base, systemctl).map_err(fdo::Error::Failed)?;
    disable_pair(base, systemctl).map_err(fdo::Error::Failed)?;
    let left = remove_schedule_files(dirs, base);
    if !left.is_empty() {
        return Err(fdo::Error::Failed(format!(
            "The timer is stopped and disabled, but {}",
            left.join("; ")
        )));
    }
    systemctl(&["daemon-reload"]).map_err(fdo::Error::Failed)?;
    Ok(format!("{base}.timer"))
}

/// `journalctl`'s arguments for the last 5 lines `unit`'s own processes
/// logged since `since_epoch`: `_SYSTEMD_UNIT=` leaves out systemd's own
/// lines about the unit ("Deactivated successfully", "Consumed … CPU time"),
/// `--since` an earlier run's, `-q` the "-- No entries --" banner.
fn journal_args(unit: &str, since_epoch: i64) -> Vec<String> {
    [
        "-q".to_string(),
        format!("_SYSTEMD_UNIT={unit}"),
        "--since".to_string(),
        format!("@{since_epoch}"),
        "-n".to_string(),
        "5".to_string(),
        "-o".to_string(),
        "cat".to_string(),
        "--no-pager".to_string(),
    ]
    .into()
}

/// The panel's system reads: the installed script, `virsh`, the
/// maintenance lock.
struct SystemPanelReads {
    script: PathBuf,
    /// The helper's running session job, read from the job map.
    running_job: Option<String>,
}

impl panel::PanelReads for SystemPanelReads {
    fn clean_runs(&self, label: &str) -> Result<u32, String> {
        clean_runs_from(&run_script(&self.script, &["clean-runs", label])?)
    }

    fn history(&self, label: &str) -> Result<Vec<serde_json::Value>, String> {
        history_from(&run_script(&self.script, &["history", label])?)
    }

    fn unit(&self, name: &str) -> Result<panel::UnitFacts, String> {
        let out = std::process::Command::new("systemctl")
            .args([
                "show",
                "--timestamp=unix",
                "-p",
                "LoadState,ActiveState,NextElapseUSecRealtime,LastTriggerUSec,Result,\
                 ExecMainStatus,ExecMainStartTimestamp,ExecMainExitTimestamp",
                name,
            ])
            .env("LC_ALL", "C")
            .output()
            .map_err(|e| format!("Cannot ask systemctl about {name}: {e}"))?;
        if !out.status.success() {
            return Err(format!(
                "systemctl show {name} failed ({}): {}",
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        let mut facts = unit_facts_from(&String::from_utf8_lossy(&out.stdout))?;
        if !facts.exists {
            return Ok(facts);
        }
        let file = Path::new(panel::UNIT_DIR).join(name);
        match std::fs::read_to_string(&file) {
            Ok(text) => {
                facts.on_calendar = unit_file_value(&text, "OnCalendar");
                facts.exec_start = unit_file_value(&text, "ExecStart");
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("Cannot read {}: {e}", file.display())),
        }
        Ok(facts)
    }

    fn schedule_bases(&self) -> Result<Vec<String>, String> {
        let units_dir = unit_links::units_dir(Path::new(CANONICAL_CONFIG))?;
        existing_schedule_bases(&unit_links::UnitDirs {
            systemd: Path::new(panel::UNIT_DIR),
            units: &units_dir,
        })
    }

    fn journal(&self, unit: &str, since_epoch: i64) -> Result<Vec<String>, String> {
        let out = std::process::Command::new("journalctl")
            .args(journal_args(unit, since_epoch))
            .env("LC_ALL", "C")
            .output()
            .map_err(|e| format!("Cannot read {unit}'s journal: {e}"))?;
        if !out.status.success() {
            return Err(format!(
                "journalctl for {unit} failed ({}): {}",
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        Ok(String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(str::to_string)
            .collect())
    }

    fn domain_state(&self, label: &str) -> Option<String> {
        let out = std::process::Command::new("virsh")
            .args(["domstate", &format!("recovery-os-updater-{label}")])
            .env("LC_ALL", "C")
            .output()
            .ok()?;
        let state = String::from_utf8_lossy(&out.stdout).trim().to_string();
        (out.status.success() && !state.is_empty()).then_some(state)
    }

    fn lock_holder(&self) -> Option<String> {
        lock_holder_at(
            Path::new(buttered_dasd::scrub::MAINTENANCE_LOCK_PATH),
            Path::new("/proc/locks"),
        )
    }

    fn session_holder(&self, label: &str) -> Result<Option<String>, String> {
        panel::session_holder_at(
            Path::new(panel::RECOVERY_VM_STATE_DIR),
            Path::new("/proc"),
            label,
        )
    }

    fn running_job(&self) -> Option<String> {
        self.running_job.clone()
    }
}

// ---------------------------------------------------------------------------
// D-Bus interface
// ---------------------------------------------------------------------------

const HELPER_PATH: &str = "/org/dasbackup/Helper1";
const HELPER_NAME: &str = "org.dasbackup.Helper1";

/// One reply shared by every call that waited for it (bd
/// DAS-Backup-Manager-5237.16: the status bar and the dashboard each ask, and
/// while a reading was slow each waiting call took the whole reading again).
#[derive(Default)]
struct SharedReply(Mutex<Option<(std::time::Instant, String)>>);

impl SharedReply {
    /// The reply `take` makes — or, for a call that arrived while another's
    /// `take` was running, that one's reply. A failed `take` is shared with
    /// nobody: the next call in line takes its own.
    async fn get<F, Fut>(&self, take: F) -> Result<String, String>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<String, String>>,
    {
        let arrived = std::time::Instant::now();
        let mut last = self.0.lock().await;
        if let Some((made, reply)) = &*last
            && *made >= arrived
        {
            return Ok(reply.clone());
        }
        let reply = take().await?;
        *last = Some((std::time::Instant::now(), reply.clone()));
        Ok(reply)
    }
}

struct HelperInterface {
    jobs: JobMap,
    conn: Connection,
    stats_cache: StatsCache,
    stats_refresh_in_flight: StatsRefreshSet,
    /// The last snapshot reading of each target, served while a job holds
    /// the targets (bd DAS-Backup-Manager-5237.16).
    kept_snapshots: Arc<health::KeptSnapshots>,
    health_reply: Arc<SharedReply>,
    /// `RecoveryOsSessionEnd` calls running now ([`SessionEndGuard`]).
    session_ends: Arc<std::sync::atomic::AtomicUsize>,
}

#[interface(name = "org.dasbackup.Helper1")]
impl HelperInterface {
    // ---- Signals ----

    #[zbus(signal)]
    async fn job_progress(
        emitter: &SignalEmitter<'_>,
        job_id: &str,
        stage: &str,
        percent: i32,
        message: &str,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn job_log(
        emitter: &SignalEmitter<'_>,
        job_id: &str,
        level: &str,
        message: &str,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn job_finished(
        emitter: &SignalEmitter<'_>,
        job_id: &str,
        success: bool,
        summary: &str,
    ) -> zbus::Result<()>;

    // ---- Async (job-returning) methods ----

    /// Run a backup job with the operations the GUI ticked (bd c4x).
    async fn backup_run(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
        mode: &str,
        sources: Vec<String>,
        targets: Vec<String>,
        dry_run: bool,
        steps: HashMap<String, zbus::OwnedVariant>,
    ) -> fdo::Result<String> {
        let sender = sender_from_header(&header)?;
        check_polkit(&self.conn, &sender, "org.dasbackup.backup").await?;

        let mode = parse_mode(mode).map_err(fdo::Error::InvalidArgs)?;
        let steps =
            backup::RunSteps::from_entries(step_entries(steps)).map_err(fdo::Error::InvalidArgs)?;
        let config = load_config()?;
        // Exactly the GUI's ticks; an empty list is a selection of nothing,
        // never "all" (BackupOptions::from_gui, tested there).
        let options = BackupOptions::from_gui(mode, sources, targets, dry_run, steps);

        start_job(
            &self.jobs,
            sender,
            "backup",
            |_| None,
            |job_id| {
                let progress = job_progress(&self.conn, &job_id);
                let cancel = progress.clone();
                let finisher = progress.clone();
                (cancel, async move {
                    // The same job the CLI runs (`backup::run_backup_job`): the
                    // two-lock interlock (bd DAS-Backup-Manager-pe6, -dca), subvolume
                    // sync (its section reaches the GUI through the job log), mounts,
                    // btrbk, unmount — a target left mounted fails the run
                    // (bd DAS-Backup-Manager-5oc) — report and record.
                    let (success, summary) = tokio::task::spawn_blocking(move || {
                        backup::run_backup_job(
                            &backup::SystemBackupHost::new(
                                Path::new(CANONICAL_CONFIG),
                                "btrdasd-helper BackupRun job",
                            ),
                            config,
                            options,
                            &*progress,
                        )
                        .finish_line(dry_run)
                    })
                    .await
                    .unwrap_or_else(|e| (false, format!("Backup task panicked: {e}")));

                    finish_job(finisher, success, summary).await;
                })
            },
        )
        .await
    }

    /// Walk backup targets and index new snapshots.
    ///
    /// If `target_path` is empty, walks ALL mounted config targets.
    /// Otherwise walks just the specified path (backwards compat).
    async fn index_walk(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
        target_path: &str,
    ) -> fdo::Result<String> {
        let sender = sender_from_header(&header)?;
        check_polkit(&self.conn, &sender, "org.dasbackup.index").await?;

        let config = load_config()?;
        let target_path = target_path.to_owned();

        start_job(
            &self.jobs,
            sender,
            "index",
            |_| None,
            |job_id| {
                let progress = job_progress(&self.conn, &job_id);
                let cancel = progress.clone();
                let finisher = progress.clone();
                (cancel, async move {
                    let result = tokio::task::spawn_blocking(move || {
                        index_walk_job(&config, &target_path, &LockSite::production(), &progress)
                    })
                    .await
                    .unwrap_or_else(|e| Err(format!("Indexing task panicked: {e}")));

                    let (success, summary) = match result {
                        Ok(msg) => (true, msg),
                        Err(msg) => (false, msg),
                    };

                    finish_job(finisher, success, summary).await;
                })
            },
        )
        .await
    }

    // ---- Index read methods (synchronous, polkit: org.dasbackup.index.read) ----

    /// Return JSON stats: {snapshots, files, spans, db_size_bytes}.
    ///
    /// **Stale-while-revalidate**: returns the cached value immediately if
    /// anything is cached for this DB path, even when the DB file's mtime
    /// has changed since the cache was populated.  A mtime mismatch fires
    /// a background refresh that updates the cache for the next call.
    /// This keeps the GUI's Health Dashboard responsive after a backup
    /// run (which bumps DB mtime via the indexer), at the cost of one
    /// indexer-run's worth of staleness for a few seconds.
    ///
    /// Concurrent refreshes are deduplicated by stats_refresh_in_flight.
    ///
    /// See DAS-Backup-Manager-aem.
    async fn index_stats(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> fdo::Result<String> {
        let sender = sender_from_header(&header)?;
        check_polkit(&self.conn, &sender, "org.dasbackup.index.read").await?;
        let db_path = canonical_db_path()?;

        // Read the file's current mtime/size cheaply on a blocking thread.
        let probe_path = db_path.clone();
        let (current_mtime, current_size) = tokio::task::spawn_blocking(move || {
            std::fs::metadata(&probe_path)
                .ok()
                .map(|m| {
                    let mtime_nanos = m
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map(|d| d.as_nanos() as i128)
                        .unwrap_or(0);
                    (mtime_nanos, m.len())
                })
                .unwrap_or((0, 0))
        })
        .await
        .map_err(|e| fdo::Error::Failed(format!("Stat probe failed: {e}")))?;

        // Examine the cache.  Three branches:
        //   1. Cache hit, mtime/size match    -> return cached, no refresh.
        //   2. Cache hit, mtime/size differ   -> return STALE cached + fire
        //                                        background refresh.
        //   3. Cache miss                     -> slow path (compute now).
        let cached_entry = self.stats_cache.lock().await.get(&db_path).cloned();
        if let Some(entry) = cached_entry {
            if entry.db_mtime_nanos != current_mtime || entry.db_size_bytes != current_size {
                // Stale — schedule background refresh.
                self.spawn_stats_refresh(db_path.clone());
            }
            return Ok(entry.json);
        }

        // Cache miss: run the slow compute synchronously this one time so
        // the caller gets a real answer.  Subsequent callers will hit the
        // cache.  If another caller is already computing for this path,
        // wait briefly and return their result.
        let cache = self.stats_cache.clone();
        let in_flight = self.stats_refresh_in_flight.clone();
        tokio::task::spawn_blocking(move || -> fdo::Result<String> {
            // Mark in-flight; on Drop the guard auto-removes.
            struct InFlightGuard {
                set: StatsRefreshSet,
                key: String,
            }
            impl Drop for InFlightGuard {
                fn drop(&mut self) {
                    self.set.blocking_lock().remove(&self.key);
                }
            }
            let already = !in_flight.blocking_lock().insert(db_path.clone());
            let _guard = InFlightGuard {
                set: in_flight.clone(),
                key: db_path.clone(),
            };
            if already {
                // Another task is computing.  Spin briefly waiting for
                // them to populate the cache, then return.  Bounded to
                // 20 s so we never exceed the GUI's 25 s deadline.
                for _ in 0..400 {
                    std::thread::sleep(std::time::Duration::from_millis(50));
                    if let Some(entry) = cache.blocking_lock().get(&db_path).cloned() {
                        return Ok(entry.json);
                    }
                }
            }

            let db = Database::open(&db_path)
                .map_err(|e| fdo::Error::Failed(format!("DB open failed: {e}")))?;
            let stats = db
                .get_stats()
                .map_err(|e| fdo::Error::Failed(format!("Stats query failed: {e}")))?;
            let meta = std::fs::metadata(&db_path)
                .map_err(|e| fdo::Error::Failed(format!("DB stat failed: {e}")))?;
            let db_size_bytes = meta.len();
            let mtime_nanos = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_nanos() as i128)
                .unwrap_or(0);
            let json = serde_json::json!({
                "snapshots": stats.snapshot_count,
                "files": stats.file_count,
                "spans": stats.span_count,
                "db_size_bytes": db_size_bytes,
            })
            .to_string();
            cache.blocking_lock().insert(
                db_path.clone(),
                StatsCacheEntry {
                    db_mtime_nanos: mtime_nanos,
                    db_size_bytes,
                    json: json.clone(),
                },
            );
            Ok(json)
        })
        .await
        .map_err(|e| fdo::Error::Failed(format!("Stats task join failed: {e}")))?
    }

    /// Return JSON array of all snapshots.
    async fn index_list_snapshots(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> fdo::Result<String> {
        let sender = sender_from_header(&header)?;
        check_polkit(&self.conn, &sender, "org.dasbackup.index.read").await?;
        let db_path = canonical_db_path()?;
        tokio::task::spawn_blocking(move || -> fdo::Result<String> {
            let db = Database::open(&db_path)
                .map_err(|e| fdo::Error::Failed(format!("DB open failed: {e}")))?;
            let snapshots = db
                .list_snapshots()
                .map_err(|e| fdo::Error::Failed(format!("List snapshots failed: {e}")))?;
            let arr: Vec<serde_json::Value> = snapshots
                .iter()
                .map(|s| {
                    serde_json::json!({
                        "id": s.id,
                        "name": s.name,
                        "ts": s.ts,
                        "source": s.source,
                        "path": s.path,
                        "indexed_at": s.indexed_at,
                    })
                })
                .collect();
            Ok(serde_json::to_string(&arr).unwrap_or_else(|_| "[]".to_string()))
        })
        .await
        .map_err(|e| fdo::Error::Failed(format!("List snapshots task join failed: {e}")))?
    }

    /// Return paginated JSON of files in a given snapshot.
    ///
    /// Returns a JSON object: `{"files": [...], "total": N, "limit": L, "offset": O}`
    /// Use limit=0 to return all files (not recommended for large snapshots).
    async fn index_list_files(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
        snapshot_id: i64,
        limit: i64,
        offset: i64,
    ) -> fdo::Result<String> {
        let sender = sender_from_header(&header)?;
        check_polkit(&self.conn, &sender, "org.dasbackup.index.read").await?;
        let db_path = canonical_db_path()?;
        tokio::task::spawn_blocking(move || -> fdo::Result<String> {
            let db = Database::open(&db_path)
                .map_err(|e| fdo::Error::Failed(format!("DB open failed: {e}")))?;

            let total = db
                .count_files_in_snapshot(snapshot_id)
                .map_err(|e| fdo::Error::Failed(format!("Count files failed: {e}")))?;

            // Default to 10000 if limit is 0 or negative (prevents giant responses)
            let effective_limit = if limit <= 0 { 10_000 } else { limit };

            let files = db
                .get_files_in_snapshot_paged(snapshot_id, effective_limit, offset)
                .map_err(|e| fdo::Error::Failed(format!("List files failed: {e}")))?;
            let arr: Vec<serde_json::Value> = files
                .iter()
                .map(|f| {
                    serde_json::json!({
                        "id": f.id,
                        "path": f.path,
                        "name": f.name,
                        "size": f.size,
                        "mtime": f.mtime,
                        "type": f.file_type,
                    })
                })
                .collect();

            let result = serde_json::json!({
                "files": arr,
                "total": total,
                "limit": effective_limit,
                "offset": offset,
            });
            Ok(serde_json::to_string(&result)
                .unwrap_or_else(|_| r#"{"files":[],"total":0,"limit":0,"offset":0}"#.to_string()))
        })
        .await
        .map_err(|e| fdo::Error::Failed(format!("List files task join failed: {e}")))?
    }

    /// FTS5 search returning JSON array of matches.
    async fn index_search(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
        query: &str,
        limit: i64,
    ) -> fdo::Result<String> {
        let sender = sender_from_header(&header)?;
        check_polkit(&self.conn, &sender, "org.dasbackup.index.read").await?;
        let db_path = canonical_db_path()?;
        let query = query.to_owned();
        tokio::task::spawn_blocking(move || -> fdo::Result<String> {
            let db = Database::open(&db_path)
                .map_err(|e| fdo::Error::Failed(format!("DB open failed: {e}")))?;
            let results = db
                .search(&query, limit)
                .map_err(|e| fdo::Error::Failed(format!("Search failed: {e}")))?;
            let arr: Vec<serde_json::Value> = results
                .iter()
                .map(|r| {
                    serde_json::json!({
                        "path": r.path,
                        "name": r.name,
                        "size": r.size,
                        "mtime": r.mtime,
                        "first_snap": r.first_snap,
                        "last_snap": r.last_snap,
                    })
                })
                .collect();
            Ok(serde_json::to_string(&arr).unwrap_or_else(|_| "[]".to_string()))
        })
        .await
        .map_err(|e| fdo::Error::Failed(format!("Search task join failed: {e}")))?
    }

    /// Return JSON array of recent backup history.
    async fn index_backup_history(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
        limit: i64,
    ) -> fdo::Result<String> {
        let sender = sender_from_header(&header)?;
        check_polkit(&self.conn, &sender, "org.dasbackup.index.read").await?;
        let db_path = canonical_db_path()?;
        tokio::task::spawn_blocking(move || -> fdo::Result<String> {
            let db = Database::open(&db_path)
                .map_err(|e| fdo::Error::Failed(format!("DB open failed: {e}")))?;
            let runs = db
                .get_backup_history(limit as usize)
                .map_err(|e| fdo::Error::Failed(format!("History query failed: {e}")))?;
            Ok(buttered_dasd::report::backup_history_json(&runs).to_string())
        })
        .await
        .map_err(|e| fdo::Error::Failed(format!("History task join failed: {e}")))?
    }

    /// Return the filesystem path for a snapshot by ID.
    async fn index_snapshot_path(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
        snapshot_id: i64,
    ) -> fdo::Result<String> {
        let sender = sender_from_header(&header)?;
        check_polkit(&self.conn, &sender, "org.dasbackup.index.read").await?;
        let db_path = canonical_db_path()?;
        tokio::task::spawn_blocking(move || -> fdo::Result<String> {
            let db = Database::open(&db_path)
                .map_err(|e| fdo::Error::Failed(format!("DB open failed: {e}")))?;
            // On a recovery drive's own OS the booted drive's copy is the one
            // to read (targets[0], by derive-recovery); an unreadable
            // configuration only costs that preference.
            let prefer_root = load_config().ok().and_then(|c| c.recovery_preferred_root());
            let path = db
                .snapshot_path_present(snapshot_id, prefer_root.as_deref(), &|p| p.is_dir())
                .map_err(|e| fdo::Error::Failed(format!("Path query failed: {e}")))?
                .ok_or_else(|| {
                    fdo::Error::Failed(format!(
                        "No copy of snapshot {snapshot_id} is present on this machine (the target it was indexed from is not mounted, and no other target holding it is)"
                    ))
                })?;
            Ok(path)
        })
        .await
        .map_err(|e| fdo::Error::Failed(format!("Snapshot path task join failed: {e}")))?
    }

    /// Restore specific files from a snapshot.
    async fn restore_files(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
        snapshot: &str,
        dest: &str,
        files: Vec<String>,
    ) -> fdo::Result<String> {
        let sender = sender_from_header(&header)?;
        check_polkit(&self.conn, &sender, "org.dasbackup.restore").await?;

        let config = load_config()?;
        let snapshot = snapshot.to_owned();
        let dest = dest.to_owned();

        start_job(
            &self.jobs,
            sender,
            "restore",
            |_| None,
            |job_id| {
                let progress = job_progress(&self.conn, &job_id);
                let cancel = progress.clone();
                let finisher = progress.clone();
                (cancel, async move {
                    let result = tokio::task::spawn_blocking(move || {
                        restore_files_job(
                            &config,
                            &snapshot,
                            &dest,
                            &files,
                            &LockSite::production(),
                            &progress,
                        )
                    })
                    .await
                    .unwrap_or_else(|e| Err(format!("Restore task panicked: {e}")));

                    let (success, summary) = match result {
                        Ok((s, msg)) => (s, msg),
                        Err(msg) => (false, msg),
                    };

                    finish_job(finisher, success, summary).await;
                })
            },
        )
        .await
    }

    /// Restore an entire snapshot to a destination.
    async fn restore_snapshot(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
        snapshot: &str,
        dest: &str,
    ) -> fdo::Result<String> {
        let sender = sender_from_header(&header)?;
        check_polkit(&self.conn, &sender, "org.dasbackup.restore").await?;

        let config = load_config()?;
        let snapshot = snapshot.to_owned();
        let dest = dest.to_owned();

        start_job(
            &self.jobs,
            sender,
            "restore",
            |_| None,
            |job_id| {
                let progress = job_progress(&self.conn, &job_id);
                let cancel = progress.clone();
                let finisher = progress.clone();
                (cancel, async move {
                    let result = tokio::task::spawn_blocking(move || {
                        restore_snapshot_job(
                            &config,
                            &snapshot,
                            &dest,
                            &LockSite::production(),
                            &progress,
                        )
                    })
                    .await
                    .unwrap_or_else(|e| Err(format!("Snapshot restore task panicked: {e}")));

                    let (success, summary) = match result {
                        Ok((s, msg)) => (s, msg),
                        Err(msg) => (false, msg),
                    };

                    finish_job(finisher, success, summary).await;
                })
            },
        )
        .await
    }

    // ---- Synchronous methods ----

    /// `config.toml` as it is on disk — comments, keys this version does not
    /// know and all — so the GUI's editor shows, and saves back, the real
    /// file (bd DAS-Backup-Manager-28il). It used to return a re-serialisation
    /// of what this version loaded, and a save from the editor then wrote
    /// that over the file.
    /// Uses config.read polkit action (allow_active=yes) so the GUI can load
    /// sources/targets on startup without prompting for admin credentials.
    async fn config_get(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> fdo::Result<String> {
        let sender = sender_from_header(&header)?;
        check_polkit(&self.conn, &sender, "org.dasbackup.config.read").await?;

        config_text_at(Path::new(CANONICAL_CONFIG))
    }

    /// What the Backup panel shows, as JSON from the parsed config: source
    /// labels, target labels and whether the boot step runs
    /// (`Config::panel_json`). The panel used to read them out of
    /// `ConfigGet`'s text line by line, which a hand-written file defeats
    /// (bd DAS-Backup-Manager-28il).
    async fn panel_config_get(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> fdo::Result<String> {
        let sender = sender_from_header(&header)?;
        check_polkit(&self.conn, &sender, "org.dasbackup.config.read").await?;

        Ok(load_config()?.panel_json())
    }

    /// The warnings the editor shows before saving `toml_content`: a JSON
    /// array of strings, one per key a known table does not have, with the
    /// nearest key it does. Reads no file and writes nothing.
    async fn config_check(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
        toml_content: &str,
    ) -> fdo::Result<String> {
        let sender = sender_from_header(&header)?;
        check_polkit(&self.conn, &sender, "org.dasbackup.config.read").await?;

        config_check_json(toml_content)
    }

    /// Write a TOML config string to disk (validates first). The text is
    /// written as submitted — comments and unknown keys included — by
    /// `Config::save_text`, and btrbk.conf regenerated from it. A change
    /// another writer made since the editor loaded the file is replaced (last
    /// writer wins, bd DAS-Backup-Manager-lxw), as it was before.
    async fn config_set(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
        toml_content: &str,
    ) -> fdo::Result<()> {
        let sender = sender_from_header(&header)?;
        check_polkit(&self.conn, &sender, "org.dasbackup.config").await?;

        let config = Config::from_toml(toml_content)
            .map_err(|e| fdo::Error::Failed(format!("Invalid TOML: {e}")))?;

        let errors = config.validate();
        if !errors.is_empty() {
            return Err(fdo::Error::Failed(format!(
                "Config validation failed: {}",
                errors.join("; ")
            )));
        }
        edit_config(|| {
            // Saving writes btrbk.conf as root at the path the config names, and
            // polkit authorizes the action, never the path (see CANONICAL_CONFIG).
            // A current config that does not load is compared with the default
            // path instead, so the GUI can repair it.
            btrbk_conf::refuse_moving_btrbk_conf_from(
                Config::load(Path::new(CANONICAL_CONFIG)),
                &config,
            )
            .map_err(fdo::Error::Failed)?;

            save_config_text(toml_content)
        })
    }

    /// Get the current backup schedule as JSON.
    /// Uses config.read polkit action (read-only, no admin auth for active sessions).
    async fn schedule_get(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> fdo::Result<String> {
        let sender = sender_from_header(&header)?;
        check_polkit(&self.conn, &sender, "org.dasbackup.config.read").await?;

        let config = load_config()?;
        let info = schedule::get_schedule(&config)
            .map_err(|e| fdo::Error::Failed(format!("Failed to get schedule: {e}")))?;

        // Serialize to JSON manually since ScheduleInfo doesn't derive Serialize.
        let json = serde_json::json!({
            "incremental_time": info.incremental_time,
            "full_schedule": info.full_schedule,
            "delay_min": info.delay_min,
            "enabled": info.enabled,
            "next_incremental": info.next_incremental,
            "next_full": info.next_full,
        });

        Ok(json.to_string())
    }

    /// Set the backup schedule parameters.
    async fn schedule_set(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
        incremental: &str,
        full: &str,
        delay: u32,
    ) -> fdo::Result<()> {
        let sender = sender_from_header(&header)?;
        check_polkit(&self.conn, &sender, "org.dasbackup.config").await?;

        let inc = if incremental.is_empty() {
            None
        } else {
            Some(incremental)
        };
        let f = if full.is_empty() { None } else { Some(full) };
        let d = if delay == 0 { None } else { Some(delay) };

        edit_config(|| {
            let mut config = load_config()?;
            schedule::set_schedule(&mut config, inc, f, d)
                .map_err(|e| fdo::Error::Failed(format!("Failed to set schedule: {e}")))?;
            save_config(&config)
        })
    }

    /// Enable or disable scheduled backups.
    async fn schedule_enable(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
        enabled: bool,
    ) -> fdo::Result<()> {
        let sender = sender_from_header(&header)?;
        check_polkit(&self.conn, &sender, "org.dasbackup.config").await?;

        let config = load_config()?;
        schedule::set_enabled(&config, enabled)
            .map_err(|e| fdo::Error::Failed(format!("Failed to set schedule enabled: {e}")))
    }

    /// Add a subvolume to a source.
    async fn subvol_add(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
        source: &str,
        name: &str,
    ) -> fdo::Result<()> {
        let sender = sender_from_header(&header)?;
        check_polkit(&self.conn, &sender, "org.dasbackup.config").await?;

        edit_config(|| {
            let mut config = load_config()?;
            subvol::add_subvolume(&mut config, source, name).map_err(fdo::Error::Failed)?;
            save_config(&config)
        })
    }

    /// Remove a subvolume from a source.
    async fn subvol_remove(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
        source: &str,
        name: &str,
    ) -> fdo::Result<()> {
        let sender = sender_from_header(&header)?;
        check_polkit(&self.conn, &sender, "org.dasbackup.config").await?;

        edit_config(|| {
            let mut config = load_config()?;
            subvol::remove_subvolume(&mut config, source, name).map_err(fdo::Error::Failed)?;
            save_config(&config)
        })
    }

    /// The subvolume/target pairs no longer backed up and the accept log,
    /// as `btrdasd subvol coverage list --json` prints them (bd
    /// DAS-Backup-Manager-sp78.4). A read-only open of the index, so the
    /// index read action guards it, as `IndexBackupHistory`.
    async fn coverage_list(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> fdo::Result<String> {
        let sender = sender_from_header(&header)?;
        check_polkit(&self.conn, &sender, "org.dasbackup.index.read").await?;
        let db_path = canonical_db_path()?;
        tokio::task::spawn_blocking(move || {
            buttered_dasd::coverage::list_json(Path::new(&db_path)).map_err(fdo::Error::Failed)
        })
        .await
        .map_err(|e| fdo::Error::Failed(format!("Coverage list task join failed: {e}")))?
    }

    /// Accept one dropped pair, named whole (bd DAS-Backup-Manager-sp78.4;
    /// never per pattern, operator 2026-11-01): it leaves the coverage
    /// record and is kept in the accept log. Returns what `subvol coverage
    /// accept` prints; a pair not reported as dropped is refused, nothing
    /// written. A write that silences a warning, so the config action
    /// guards it, as `SubvolAdd`.
    async fn coverage_accept(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
        volume: &str,
        subvolume: &str,
        target: &str,
    ) -> fdo::Result<String> {
        let sender = sender_from_header(&header)?;
        check_polkit(&self.conn, &sender, "org.dasbackup.config").await?;
        let db_path = canonical_db_path()?;
        let pair = buttered_dasd::coverage::Pair {
            volume: volume.to_string(),
            subvolume: subvolume.to_string(),
            target: target.to_string(),
        };
        tokio::task::spawn_blocking(move || {
            buttered_dasd::coverage::accept_pair(
                Path::new(&db_path),
                &pair,
                &buttered_dasd::coverage::now_rfc3339(),
            )
            .map_err(fdo::Error::Failed)
        })
        .await
        .map_err(|e| fdo::Error::Failed(format!("Coverage accept task join failed: {e}")))?
    }

    /// What `btrdasd raid accept <label>` would show (bd
    /// DAS-Backup-Manager-su1b.11): the explanation when the guard refuses the
    /// RAID-1 target for split brain now, else an error saying why there is
    /// nothing to accept. It probe-mounts the target read-only, so it takes
    /// the maintenance lock, without waiting.
    async fn raid_accept_preview(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
        label: &str,
    ) -> fdo::Result<String> {
        let sender = sender_from_header(&header)?;
        check_polkit(&self.conn, &sender, RAID_ACCEPT_ACTION).await?;
        let config = load_config()?;
        let db_path = config.general.db_path.clone();
        let label = label.to_string();
        tokio::task::spawn_blocking(move || {
            let held = raid_accept_maintenance("btrdasd-helper RaidAcceptPreview")?;
            mount::raid_accept_preview(
                &config,
                &label,
                Path::new(&db_path),
                &buttered_dasd::progress::NullProgress,
                &held,
            )
            .map_err(fdo::Error::Failed)
        })
        .await
        .map_err(|e| fdo::Error::Failed(format!("RaidAcceptPreview task join failed: {e}")))?
    }

    /// `btrdasd raid accept <label>` for the GUI (bd
    /// DAS-Backup-Manager-su1b.11): `typed` is what the operator typed
    /// after reading the preview, compared with the label here, exactly;
    /// anything else accepts nothing. Under the backup singleton and the
    /// maintenance lock, both taken without waiting, as `raid accept` does.
    /// Its own polkit action, authenticated every time (`auth_admin`).
    async fn raid_accept(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
        label: &str,
        typed: &str,
    ) -> fdo::Result<String> {
        let sender = sender_from_header(&header)?;
        check_polkit(&self.conn, &sender, RAID_ACCEPT_ACTION).await?;
        let config = load_config()?;
        let db_path = config.general.db_path.clone();
        let (label, typed) = (label.to_string(), typed.to_string());
        tokio::task::spawn_blocking(move || {
            let job = "btrdasd-helper RaidAccept";
            let singleton = match backup::SingletonHeld::try_acquire_at(
                Path::new(backup::BACKUP_LOCK_PATH),
                job,
            ) {
                Ok(Some(held)) => held,
                Ok(None) => {
                    return Err(fdo::Error::Failed(format!(
                        "Not accepted, nothing changed: {} holds {}",
                        maintenance::holder_of(Path::new(backup::BACKUP_LOCK_PATH)),
                        backup::BACKUP_LOCK_PATH
                    )));
                }
                Err(e) => return Err(fdo::Error::Failed(e.to_string())),
            };
            let held = raid_accept_maintenance(job)?;
            let mut confirm = |_explanation: &str| Ok(typed.clone());
            let done = mount::raid_accept(
                &config,
                &label,
                Path::new(&db_path),
                // No member picker in the GUI: a both-present split is
                // refused here, naming the command line (bd su1b.21).
                buttered_dasd::raid_guard::Terminal {
                    confirm: &mut confirm,
                    ask: None,
                },
                &buttered_dasd::progress::NullProgress,
                &singleton,
                &held,
            )
            .map_err(fdo::Error::Failed)?;
            eprintln!(
                "[warn] raid accept of target {label:?} by {sender}: accepted; {} rejected",
                done.accepted.after.rejected.len()
            );
            let mut summary = format!(
                "Accepted: target '{label}' now runs on {}. The drive given up is refused \
                 until it is wiped or removed from the filesystem.",
                done.accepted
                    .after
                    .members
                    .iter()
                    .map(|m| format!("devid {} {}", m.devid, m.dev_uuid))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            for w in &done.warnings {
                summary.push_str(&format!("\nWarning: {w}"));
            }
            Ok(summary)
        })
        .await
        .map_err(|e| fdo::Error::Failed(format!("RaidAccept task join failed: {e}")))?
    }

    /// `btrdasd scrub pause` for the GUI (bd DAS-Backup-Manager-su1b.18): asks
    /// the running pass to yield and end `paused`, waiting up to
    /// `PAUSE_ANSWER_SECS`. The wait runs on the blocking pool, so the daemon
    /// keeps serving other calls; the client calls it asynchronously.
    async fn scrub_pause(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> fdo::Result<String> {
        let sender = sender_from_header(&header)?;
        check_polkit(&self.conn, &sender, SCRUB_PAUSE_ACTION).await?;
        // The name is for the record: a lookup that fails never stops a pause.
        let uid = caller_uid(&self.conn, &sender).await.ok();
        tokio::task::spawn_blocking(move || {
            let by = pause_requester(&sender, uid, uid.and_then(user_name).as_deref());
            let paths = buttered_dasd::scrub::PausePaths::production();
            let text = scrub_pause_text(
                &paths,
                &by,
                std::time::Duration::from_secs(buttered_dasd::scrub::PAUSE_ANSWER_SECS),
                std::time::Duration::from_secs(1),
            )?;
            eprintln!("[info] scrub pause ({by}): {text}");
            Ok(text)
        })
        .await
        .map_err(|e| fdo::Error::Failed(format!("ScrubPause task join failed: {e}")))?
    }

    /// `btrdasd scrub resume` for the GUI (bd DAS-Backup-Manager-su1b.18):
    /// lifts the pause and starts `das-scrub.service` without waiting.
    async fn scrub_resume(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> fdo::Result<String> {
        let sender = sender_from_header(&header)?;
        check_polkit(&self.conn, &sender, SCRUB_RESUME_ACTION).await?;
        tokio::task::spawn_blocking(move || {
            let paths = buttered_dasd::scrub::PausePaths::production();
            let text = scrub_resume_text(&paths, &start_scrub_unit)?;
            eprintln!("[info] scrub resume ({sender}): {text}");
            Ok(text)
        })
        .await
        .map_err(|e| fdo::Error::Failed(format!("ScrubResume task join failed: {e}")))?
    }

    /// Query system health and return a JSON report.
    ///
    /// Auto-mounts targets first so disk space, SMART, and snapshot data are
    /// available, then unmounts any targets this call mounted.
    async fn health_query(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> fdo::Result<String> {
        let started = std::time::Instant::now();
        let sender = sender_from_header(&header)?;
        let polkit_start = std::time::Instant::now();
        check_polkit(&self.conn, &sender, "org.dasbackup.health").await?;
        let polkit_took = polkit_start.elapsed();

        let load_start = std::time::Instant::now();
        let config = load_config()?;
        let load_took = load_start.elapsed();

        // Run the entire health query (blocking I/O: smartctl, btrfs, mount)
        // inside spawn_blocking.  Do NOT auto-mount — the health report should
        // reflect the actual mount state so the user sees which targets are
        // available vs disconnected.
        let handed_over = std::time::Instant::now();
        let kept = self.kept_snapshots.clone();
        let take = move || async move {
            tokio::task::spawn_blocking(move || -> Result<String, String> {
                let mut times = health::StepTimes::default();
                times.record("polkit", polkit_took);
                // Both outside get_health_with, so a slow one would show only as
                // untimed (bd DAS-Backup-Manager-tobl). `queued` includes the wait
                // for a reading another call was taking.
                times.record("config load", load_took);
                times.record("queued", handed_over.elapsed());
                // While a job holds the targets their snapshot directories are
                // not walked: each target's kept reading is served, with its age
                // (bd DAS-Backup-Manager-5237.16).
                // A lock whose state cannot be read counts as held; said once,
                // or the dashboard reads "a job is using the targets" with no
                // job and nothing in the journal (bd DAS-Backup-Manager-5237.19).
                let busy = times
                    .time("lock table", health::targets_hold_state)
                    .unwrap_or_else(|why| {
                        static SAID: std::sync::atomic::AtomicBool =
                            std::sync::atomic::AtomicBool::new(false);
                        if !SAID.swap(true, std::sync::atomic::Ordering::Relaxed) {
                            eprintln!(
                                "btrdasd-helper: treating the targets as held by a job: {why}"
                            );
                        }
                        true
                    });
                let labels: Vec<&str> = config.targets.iter().map(|t| t.label.as_str()).collect();
                kept.keep_only(&labels);
                // Whether a scrub pass (or setup, which takes the same lock)
                // holds the scrub singleton, read without taking it: the GUI
                // offers Pause before any target has an attempt of this pass
                // (bd DAS-Backup-Manager-su1b.28). Unread is not "running".
                let scrub_running = health::lock_file_state(
                    &buttered_dasd::scrub::PausePaths::production().singleton,
                )
                .unwrap_or(false);
                let now_epoch = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                let report = health::get_health_with(&config, &mut times, busy, &|label, mount| {
                    kept.answer(label, mount, busy, now_epoch, &health::read_snapshots)
                });
                // Logged whatever the outcome: a slow failure is still the slow step
                // the GUI timed out on (bd DAS-Backup-Manager-amsg).
                if let Some(line) =
                    health::slow_health_warning(started.elapsed(), SLOW_HEALTH_QUERY, &times)
                {
                    eprintln!("btrdasd-helper: {line}");
                }
                let report = report.map_err(|e| format!("Health query failed: {e}"))?;

                let status_str = match report.status {
                    health::HealthStatus::Healthy => "healthy",
                    health::HealthStatus::Warning => "warning",
                    health::HealthStatus::Critical => "critical",
                };

                let targets_json: Vec<serde_json::Value> = report
                    .targets
                    .iter()
                    .map(|t| {
                        serde_json::json!({
                            "label": t.label,
                            "serial": t.serial,
                            "mounted": t.mounted,
                            "total_bytes": t.total_bytes,
                            "used_bytes": t.used_bytes,
                            "usage_percent": t.usage_percent(),
                            "snapshot_count": t.snapshot_count,
                            "snapshot_reading_age_secs": t.snapshot_reading_age_secs,
                            "smart_status": t.smart_status,
                            "temperature_c": t.temperature_c,
                            "power_on_hours": t.power_on_hours,
                            "errors": t.errors,
                            "scrub": scrub_health_json(&t.scrub),
                        })
                    })
                    .collect();

                let growth_json =
                    growth_series_json(&report.growth_points, &live_totals(&report.targets));

                // Service status
                let btrbk_available = std::process::Command::new("which")
                    .arg("btrbk")
                    .output()
                    .is_ok_and(|o| o.status.success());
                let timer_output = std::process::Command::new("systemctl")
                    .args([
                        "show",
                        "das-backup.timer",
                        "--property=ActiveState,NextElapseUSecRealtime",
                    ])
                    .output()
                    .ok()
                    .and_then(|o| String::from_utf8(o.stdout).ok())
                    .unwrap_or_default();
                let timer_enabled = timer_output.contains("ActiveState=active");
                let timer_next = timer_output
                    .lines()
                    .find(|l| l.starts_with("NextElapseUSecRealtime="))
                    .and_then(|l| l.strip_prefix("NextElapseUSecRealtime="))
                    .filter(|v| !v.is_empty() && *v != "n/a")
                    .map(String::from);
                let drives_mounted = report.targets.iter().filter(|t| t.mounted).count();

                // Compute last_backup_age_secs from report.last_backup
                let last_backup_age_secs: Option<i64> =
                    report.last_backup.as_ref().and_then(|lb| {
                        use std::time::{SystemTime, UNIX_EPOCH};
                        let parts: Vec<&str> = lb.split_whitespace().collect();
                        if parts.len() != 2 {
                            return None;
                        }
                        let date_parts: Vec<&str> = parts[0].split('-').collect();
                        let time_parts: Vec<&str> = parts[1].split(':').collect();
                        if date_parts.len() != 3 || time_parts.len() != 2 {
                            return None;
                        }
                        let year: i32 = date_parts[0].parse().ok()?;
                        let month: u32 = date_parts[1].parse().ok()?;
                        let day: u32 = date_parts[2].parse().ok()?;
                        let hour: u64 = time_parts[0].parse().ok()?;
                        let minute: u64 = time_parts[1].parse().ok()?;

                        let y = if month <= 2 { year - 1 } else { year } as i64;
                        let m = if month <= 2 { month + 9 } else { month - 3 } as i64;
                        let era = if y >= 0 { y } else { y - 399 } / 400;
                        let yoe = y - era * 400;
                        let doy = (153 * m + 2) / 5 + day as i64 - 1;
                        let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
                        let days = era * 146_097 + doe - 719_468;
                        let backup_secs = days * 86400 + hour as i64 * 3600 + minute as i64 * 60;

                        let now_secs = SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .map(|d| d.as_secs() as i64)
                            .unwrap_or(0);
                        Some(now_secs - backup_secs)
                    });

                let json = serde_json::json!({
                    "status": status_str,
                    "targets": targets_json,
                    "last_backup": report.last_backup,
                    "warnings": report.warnings,
                    "growth": growth_json,
                    "scrub_running": scrub_running,
                    "scrub_thresholds": {
                        "enabled": config.scrub.enabled,
                        "warn_age_days": config.scrub.warn_age_days,
                        "fail_age_days": config.scrub.fail_age_days,
                    },
                    "services": {
                        "btrbk_available": btrbk_available,
                        "timer_enabled": timer_enabled,
                        "timer_next": timer_next,
                        "last_backup": report.last_backup,
                        "last_backup_age_secs": last_backup_age_secs,
                        "targets_busy": report.targets_busy,
                        "drives_mounted": drives_mounted,
                    },
                });

                Ok(json.to_string())
            })
            .await
            .unwrap_or_else(|e| Err(format!("Health query task panicked: {e}")))
        };

        self.health_reply
            .get(take)
            .await
            .map_err(fdo::Error::Failed)
    }

    /// The recovery-drive panel's document (bd DAS-Backup-Manager-8249).
    async fn recovery_os_status(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> fdo::Result<String> {
        let sender = sender_from_header(&header)?;
        check_polkit(&self.conn, &sender, "org.dasbackup.health").await?;
        let config = load_config()?;
        let running_job = self
            .jobs
            .lock()
            .await
            .iter()
            .find(|(_, (_, _, _, kind))| *kind == SESSION_KIND)
            .map(|(id, _)| id.clone());
        tokio::task::spawn_blocking(move || {
            let state = recovery_os::load_state(&recovery_os::state_path());
            let host = recovery_os::host_versions();
            let today = buttered_dasd::caldate::local_today();
            let reads = SystemPanelReads {
                script: PathBuf::from(session::SCRIPT),
                running_job,
            };
            let now = now_epoch().map_err(fdo::Error::Failed)?;
            Ok(panel::status_json(&config, &state, &host, &today, now, &reads).to_string())
        })
        .await
        .map_err(|e| fdo::Error::Failed(format!("The recovery-OS status task panicked: {e}")))?
    }

    /// Start a recovery-OS session (`recovery-os-vm.sh session …`) as a job;
    /// returns its id. `mode` is `sequential`, `parallel`, or empty for none
    /// (one drive, or the script's choice for two). Refused before the script
    /// starts while another session job, a record job, a scheduled-session
    /// service or a `RecoveryOsSessionEnd` runs, naming it. `JobCancel` is the only way to stop it: it sends SIGINT to
    /// the script's process group once. In --mode parallel the signal reaches
    /// both drives' sessions (the script starts them with SIGINT deliverable;
    /// bd DAS-Backup-Manager-c8lf).
    async fn recovery_os_session(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
        labels: Vec<String>,
        unattended: bool,
        mode: &str,
        accept_boot_record_risk: bool,
    ) -> fdo::Result<String> {
        let sender = sender_from_header(&header)?;
        check_polkit(&self.conn, &sender, "org.dasbackup.recovery-os").await?;

        let config = load_config()?;
        // An `as` argument cannot say "not specified": an empty list is a
        // selection of nothing, and validate refuses it.
        let req = session::SessionRequest {
            labels,
            unattended,
            mode: (!mode.is_empty()).then(|| mode.to_string()),
            accept_boot_record_risk,
        };
        req.validate(&config).map_err(fdo::Error::InvalidArgs)?;

        let units = update_unit_names(&config);
        let states = tokio::task::spawn_blocking(move || read_active_states(&units))
            .await
            .map_err(|e| fdo::Error::Failed(format!("The unit-state task panicked: {e}")))?
            .map_err(fdo::Error::Failed)?;

        // Checked and inserted under one job-map lock (`start_job`), and the
        // count of session ends is read under the lock `RecoveryOsSessionEnd`
        // raises it under (bd DAS-Backup-Manager-1ley).
        let unit_states: Vec<(&str, &str)> = states
            .iter()
            .map(|(u, s)| (u.as_str(), s.as_str()))
            .collect();
        start_job(
            &self.jobs,
            sender,
            SESSION_KIND,
            |running| {
                record_busy(
                    running,
                    &unit_states,
                    self.session_ends.load(std::sync::atomic::Ordering::SeqCst),
                )
            },
            |job_id| {
                let progress = job_progress(&self.conn, &job_id);
                let cancel = progress.clone();
                let finisher = progress.clone();
                (cancel, async move {
                    let result = tokio::task::spawn_blocking(move || {
                        session::run_session(
                            &session::SystemSpawner,
                            Path::new(session::SCRIPT),
                            &config,
                            &req,
                            &*progress,
                        )
                    })
                    .await;
                    let (success, summary) = match result {
                        // Exit 0 only; exit 5 is `false`, "warnings: …".
                        Ok(Ok(out)) => (out.success(), out.summary()),
                        Ok(Err(e)) => (false, e),
                        Err(e) => (false, format!("The recovery-OS session task panicked: {e}")),
                    };
                    finish_job(finisher, success, summary).await;
                })
            },
        )
        .await
    }

    /// End a drive's session (`recovery-os-vm.sh session-end <label>`):
    /// `(exit 0, the script's last lines)`.
    async fn recovery_os_session_end(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
        label: &str,
    ) -> fdo::Result<(bool, String)> {
        let sender = sender_from_header(&header)?;
        check_polkit(&self.conn, &sender, "org.dasbackup.recovery-os").await?;

        let label = configured_mirror_label(label)?;
        let units = update_unit_names(&load_config()?);
        let states = tokio::task::spawn_blocking(move || read_active_states(&units))
            .await
            .map_err(|e| fdo::Error::Failed(format!("The unit-state task panicked: {e}")))?
            .map_err(fdo::Error::Failed)?;
        // Marked in flight under the lock that checked, so a record arriving
        // now sees it (bd DAS-Backup-Manager-5j2x).
        let _ending = {
            let jobs = self.jobs.lock().await;
            let running: Vec<(&str, &str)> = jobs
                .iter()
                .map(|(id, (_, _, _, kind))| (id.as_str(), *kind))
                .collect();
            let unit_states: Vec<(&str, &str)> = states
                .iter()
                .map(|(u, s)| (u.as_str(), s.as_str()))
                .collect();
            if let Some(why) = session_end_busy(&running, &unit_states) {
                return Err(fdo::Error::Failed(why));
            }
            SessionEndGuard::begin(&self.session_ends)
        };
        let (status, text) = tokio::task::spawn_blocking(move || {
            run_script_merged(
                Path::new(session::SCRIPT),
                &["session-end".to_string(), label],
            )
        })
        .await
        .map_err(|e| fdo::Error::Failed(format!("The session-end task panicked: {e}")))?
        .map_err(fdo::Error::Failed)?;
        Ok((status.success(), last_lines(&text, 12)))
    }

    /// Record one recovery drive's OS (`btrdasd recovery-os record <label>`)
    /// as a job; returns its id. It is the CLI's own library job
    /// (`backup::record_recovery_os_job`): it takes the backup singleton and
    /// the maintenance lock itself, defers if either is held, mounts the drive
    /// read-only, verifies it is the filesystem it must be, reads it, writes
    /// the boot record and unmounts. The method mounts nothing by any other
    /// route. `JobFinished` says how it ended (success is the CLI's exit 0;
    /// 3 and 75 are failures). Refused before anything runs for a label that
    /// is no configured `role = "mirror"` target, and, naming it, while a
    /// session job, a record job, a scheduled session service or a
    /// `RecoveryOsSessionEnd` is running.
    async fn recovery_os_record(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
        label: &str,
    ) -> fdo::Result<String> {
        let sender = sender_from_header(&header)?;
        check_polkit(&self.conn, &sender, "org.dasbackup.recovery-os").await?;

        let config = load_config()?;
        let label = mirror_label_in(&config, label)?;
        let units = update_unit_names(&config);
        let states = tokio::task::spawn_blocking(move || read_active_states(&units))
            .await
            .map_err(|e| fdo::Error::Failed(format!("The unit-state task panicked: {e}")))?
            .map_err(fdo::Error::Failed)?;

        // Checked and inserted under one job-map lock (`start_job`), and the
        // count of session ends is read under the lock that
        // `RecoveryOsSessionEnd` raises it under.
        let unit_states: Vec<(&str, &str)> = states
            .iter()
            .map(|(u, s)| (u.as_str(), s.as_str()))
            .collect();
        start_job(
            &self.jobs,
            sender,
            RECORD_KIND,
            |running| {
                record_busy(
                    running,
                    &unit_states,
                    self.session_ends.load(std::sync::atomic::Ordering::SeqCst),
                )
            },
            |job_id| {
                let progress = job_progress(&self.conn, &job_id);
                let cancel = progress.clone();
                let finisher = progress.clone();
                (cancel, async move {
                    let (success, summary) = tokio::task::spawn_blocking(move || {
                        backup::record_recovery_os_job(
                            &backup::SystemRecordHost {
                                job: "btrdasd-helper RecoveryOsRecord job".into(),
                            },
                            &config,
                            &[label],
                            &*progress,
                        )
                        .finish_line()
                    })
                    .await
                    .unwrap_or_else(|e| {
                        (false, format!("The recovery-OS record task panicked: {e}"))
                    });
                    finish_job(finisher, success, summary).await;
                })
            },
        )
        .await
    }

    /// Schedule an unattended session of `labels` (one drive, or both) at
    /// `at_epoch` (seconds since the epoch, at least 120 s ahead) as the
    /// generated pair `das-recovery-os-update-<label|both>.{service,timer}`
    /// in /etc/systemd/system; `at_epoch == 0` clears that schedule. `mode`
    /// is `sequential`, `parallel`, or empty. Returns the timer's unit name
    /// (`<base>.timer`), set or cleared. Refused (InvalidArgs, with the
    /// reason) for anything `panel::validate_schedule` refuses, and for a
    /// unit file that is a symlink (a masked unit: never written through);
    /// every systemctl failure is `Failed` with its stderr, and a failed
    /// reload, enable or restart stops the timer and leaves no unit file
    /// behind (dropping any previous schedule of the same unit, as it says).
    async fn recovery_os_schedule_set(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
        labels: Vec<String>,
        at_epoch: i64,
        mode: &str,
    ) -> fdo::Result<String> {
        let sender = sender_from_header(&header)?;
        check_polkit(&self.conn, &sender, "org.dasbackup.recovery-os").await?;

        let config = load_config()?;
        let mode = (!mode.is_empty()).then(|| mode.to_string());
        let (log_labels, log_mode) = (labels.clone(), mode.clone());
        let written = tokio::task::spawn_blocking(move || -> fdo::Result<String> {
            let _one = SCHEDULE_WRITE
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let units_dir = unit_links::units_dir(Path::new(CANONICAL_CONFIG))
                .map_err(fdo::Error::Failed)?;
            let dirs = unit_links::UnitDirs {
                systemd: Path::new(panel::UNIT_DIR),
                units: &units_dir,
            };
            if at_epoch == 0 {
                let configured: Vec<String> = config
                    .targets
                    .iter()
                    .filter(|t| t.role == buttered_dasd::config::TargetRole::Mirror)
                    .map(|t| t.label.clone())
                    .collect();
                let existing = existing_schedule_bases(&dirs).map_err(fdo::Error::Failed)?;
                if let Some(base) = orphan_clear_base(&configured, &labels, &existing)? {
                    return schedule_clear(&dirs, &base, &system_service_state, &system_systemctl);
                }
                session::SessionRequest {
                    labels: labels.clone(),
                    unattended: true,
                    mode: mode.clone(),
                    accept_boot_record_risk: false,
                }
                .validate(&config)
                .map_err(fdo::Error::InvalidArgs)?;
                return schedule_clear(
                    &dirs,
                    &panel::unit_base(&labels),
                    &system_service_state,
                    &system_systemctl,
                );
            }
            let state = match recovery_os::load_state(&recovery_os::state_path()) {
                Ok(Some(s)) => s,
                Ok(None) => {
                    return Err(fdo::Error::InvalidArgs(
                        "There is no boot record yet, so no drive can be scheduled unattended (let a backup run record the drives).".into(),
                    ));
                }
                Err(e) => {
                    return Err(fdo::Error::Failed(format!(
                        "The boot record cannot be read: {e}"
                    )));
                }
            };
            let existing = existing_schedule_bases(&dirs).map_err(fdo::Error::Failed)?;
            let now = now_epoch().map_err(fdo::Error::Failed)?;
            panel::validate_schedule(
                &config,
                &state,
                &labels,
                at_epoch,
                mode.as_deref(),
                now,
                &existing,
            )
            .map_err(fdo::Error::InvalidArgs)?;
            schedule_install(
                &dirs,
                &labels,
                at_epoch,
                mode.as_deref(),
                Path::new(session::SCRIPT),
                &system_service_state,
                &system_systemctl,
            )
        })
        .await
        .map_err(|e| fdo::Error::Failed(format!("The schedule task panicked: {e}")))?;
        // One line of its own per privileged write (bd DAS-Backup-Manager-3gzs.3):
        // polkit's audit line names no label, systemd's reload no calendar.
        eprintln!(
            "{}",
            schedule_write_line(
                sender.as_str(),
                &log_labels,
                at_epoch,
                log_mode.as_deref(),
                written
                    .as_ref()
                    .map(String::as_str)
                    .map_err(|e| e.to_string()),
            )
        );
        written
    }

    /// The VNC socket of a drive's running session, made reachable by the
    /// CALLER's uid (`recovery-os-vm.sh console-socket <label> <uid>`).
    async fn recovery_os_console(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
        label: &str,
    ) -> fdo::Result<String> {
        let sender = sender_from_header(&header)?;
        check_polkit(&self.conn, &sender, "org.dasbackup.recovery-os").await?;

        let label = configured_mirror_label(label)?;
        // The caller's uid, from the bus; a failed lookup is an error, never
        // uid 0.
        let uid = caller_uid(&self.conn, &sender).await?;

        tokio::task::spawn_blocking(move || {
            let uid = uid.to_string();
            run_script(
                Path::new(session::SCRIPT),
                &["console-socket", &label, &uid],
            )
            .and_then(|out| console_path_from(&out))
        })
        .await
        .map_err(|e| fdo::Error::Failed(format!("The console task panicked: {e}")))?
        .map_err(fdo::Error::Failed)
    }

    /// Cancel a running job.
    async fn job_cancel(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
        job_id: &str,
    ) -> fdo::Result<bool> {
        let sender = sender_from_header(&header)?;
        // The action that authorized starting a job of this kind; an unknown
        // id is checked as a backup job, as before.
        let kind = self
            .jobs
            .lock()
            .await
            .get(job_id)
            .map_or("", |(_, _, _, kind)| *kind);
        check_polkit(&self.conn, &sender, cancel_action(kind)).await?;

        let jobs = self.jobs.lock().await;
        // Ownership is a property of the JOB, and polkit only answered a
        // question about the caller. Check both.
        match jobs.get(job_id) {
            None => Ok(false),
            Some((_, _, owner, _)) if *owner != sender => Err(fdo::Error::AccessDenied(format!(
                "Job '{job_id}' belongs to another client"
            ))),
            // The task is NOT aborted: that only stopped the job from ever
            // sending JobFinished while its blocking work went on as root,
            // holding the backup locks. The job is marked cancelled — its
            // progress is no longer sent — and it stops at its next safe
            // boundary: a lock wait at once, otherwise once the stage in
            // progress (a btrbk send, a btrfs operation, a write, an
            // unmount) has finished, never in the middle of one. It still
            // unmounts what it mounted, lets go of its locks and records
            // itself, then ends with exactly one JobFinished: failed,
            // "cancelled …", when it stopped early; its real outcome, saying
            // the cancel came too late, when nothing was left to stop
            // (bd DAS-Backup-Manager-yq2).
            Some((_, progress, _, _)) => {
                progress.cancel();
                Ok(true)
            }
        }
    }
}

impl HelperInterface {
    /// Spawn a background task that recomputes IndexStats for `db_path`
    /// and writes the fresh entry into the cache.  Deduplicated by the
    /// stats_refresh_in_flight set so concurrent refresh requests for the
    /// same path collapse to a single compute.  Called from index_stats
    /// on the stale-while-revalidate path; never blocks the caller.
    fn spawn_stats_refresh(&self, db_path: String) {
        let cache = self.stats_cache.clone();
        let in_flight = self.stats_refresh_in_flight.clone();
        tokio::spawn(async move {
            // Claim the in-flight slot.  If another task already holds it,
            // we drop out — they'll populate the cache for us.
            {
                let mut guard = in_flight.lock().await;
                if !guard.insert(db_path.clone()) {
                    return;
                }
            }
            let cache_inner = cache.clone();
            let path_inner = db_path.clone();
            let outcome = tokio::task::spawn_blocking(move || -> Result<(), String> {
                let entry = compute_stats_entry(&path_inner)?;
                cache_inner
                    .blocking_lock()
                    .insert(path_inner.clone(), entry);
                Ok(())
            })
            .await;
            // `let _ = ... .await` here discarded BOTH the task error and the
            // refresh error. A refresh that cannot open the DB leaves the stale
            // entry in place, and index_stats then re-fires a refresh on every
            // single call — failing every time, in total silence, while the GUI
            // Health Dashboard serves an index snapshot from before the failure
            // and dates it with nothing (bd DAS-Backup-Manager-8wx).
            match outcome {
                Ok(Ok(())) => {}
                Ok(Err(e)) => eprintln!(
                    "btrdasd-helper: IndexStats refresh for {db_path} FAILED ({e}) — \
                     the cached value is now stale and will keep being served"
                ),
                Err(e) => eprintln!(
                    "btrdasd-helper: IndexStats refresh task for {db_path} panicked ({e}) — \
                     the cached value is now stale and will keep being served"
                ),
            }
            in_flight.lock().await.remove(&db_path);
        });
    }
}

// ---------------------------------------------------------------------------
// The jobs that mount the backup targets
//
// Each waits for the DAS maintenance lock first (`maintenance::hold_for_job`,
// which logs who holds it and stops waiting if the job is cancelled), so a
// GUI index or restore never mounts a target another job is using — a backup,
// a scrub, or a recovery drive lent to a VM (bd DAS-Backup-Manager-frb).
// ---------------------------------------------------------------------------

/// `IndexWalk`: index every mounted target, or only `target_path`.
fn index_walk_job(
    config: &Config,
    target_path: &str,
    site: &LockSite,
    progress: &OrderedProgress,
) -> Result<String, String> {
    let held = maintenance::hold_for_job(site, "btrdasd-helper IndexWalk job", progress)?;
    let mut guard = mount::ensure_targets_mounted(
        config,
        buttered_dasd::raid_guard::Job::IndexWalk,
        progress,
        &held,
    )
    .map_err(|e| format!("Mount failed: {e}"))?;

    let db = Database::open(&config.general.db_path).map_err(|e| format!("DB open failed: {e}"))?;

    // Collect target paths to walk (detect udisks2 mounts too)
    let paths: Vec<String> = if target_path.is_empty() {
        config
            .targets
            .iter()
            .filter_map(|t| health::find_any_mount(&t.mount, &t.serial, &t.role))
            .collect()
    } else {
        vec![target_path.to_owned()]
    };

    let mut total_discovered = 0usize;
    let mut total_indexed = 0usize;
    let mut total_skipped = 0usize;
    let mut errors = Vec::new();

    progress.on_stage("Indexing targets", paths.len() as u64);
    let mut cancelled = None;
    for (i, path) in paths.iter().enumerate() {
        // A boundary before each target: a walk in progress is never cut.
        if progress::stop_requested(progress) {
            let done = if i == 0 {
                "mounting the targets".to_string()
            } else {
                format!("indexing {i} of {} targets", paths.len())
            };
            cancelled = Some(backup::cancelled_line(&done, &paths[i..].join(", ")));
            break;
        }
        progress.on_progress(
            (i + 1) as u64,
            paths.len() as u64,
            &format!("Walking {path}"),
        );
        match indexer::walk(Path::new(path), &db) {
            Ok(r) => {
                total_discovered += r.snapshots_discovered;
                total_indexed += r.snapshots_indexed;
                total_skipped += r.snapshots_skipped;
            }
            Err(e) => {
                errors.push(format!("{path}: {e}"));
            }
        }
    }

    let still_mounted = guard.unmount(progress);

    let res = if let Some(cancelled) = cancelled {
        Err(format!(
            "{cancelled} — indexed {total_indexed} new snapshots \
             ({total_discovered} discovered, {total_skipped} skipped)"
        ))
    } else if !errors.is_empty() && total_indexed == 0 {
        Err(format!("Indexing failed: {}", errors.join("; ")))
    } else {
        let mut msg = format!(
            "Indexed {total_indexed} new snapshots ({total_discovered} discovered, {total_skipped} skipped)"
        );
        if !errors.is_empty() {
            msg.push_str(&format!(" [warnings: {}]", errors.join("; ")));
        }
        Ok(msg)
    };
    mount::fail_if_still_mounted(res, &still_mounted)
}

/// `RestoreFiles`: restore `files` from `snapshot` into `dest`.
fn restore_files_job(
    config: &Config,
    snapshot: &str,
    dest: &str,
    files: &[String],
    site: &LockSite,
    progress: &OrderedProgress,
) -> Result<(bool, String), String> {
    let held = maintenance::hold_for_job(site, "btrdasd-helper RestoreFiles job", progress)?;
    let mut guard = mount::ensure_targets_mounted(
        config,
        buttered_dasd::raid_guard::Job::RestoreFiles,
        progress,
        &held,
    )
    .map_err(|e| format!("Mount failed: {e}"))?;

    let file_refs: Vec<&str> = files.iter().map(|s| s.as_str()).collect();
    // A boundary: mounted, nothing restored yet.
    let res = if progress::stop_requested(progress) {
        Err(backup::cancelled_line("mounting the targets", "restore"))
    } else {
        match restore::restore_files(
            Path::new(snapshot),
            &file_refs,
            Path::new(dest),
            &config.restore.allowed_roots,
            &restore::snapshot_source_roots(config),
            progress,
        ) {
            Ok(r) => Ok((
                r.errors.is_empty(),
                format!(
                    "Restored {} ({} bytes), {} errors",
                    files_phrase(r.files_restored),
                    r.bytes_restored,
                    r.errors.len()
                ),
            )),
            Err(e) => Err(format!("Restore failed: {e}")),
        }
    };

    let still_mounted = guard.unmount(progress);
    mount::fail_if_still_mounted(res, &still_mounted)
}

/// "N files", or "the whole snapshot (file count not taken)" when the restore
/// counted none (a send/receive); never "0 files" for a count not taken.
fn files_phrase(files: Option<usize>) -> String {
    files.map_or_else(
        || "the whole snapshot (file count not taken)".to_string(),
        |n| format!("{n} files"),
    )
}

/// `RestoreSnapshot`: restore all of `snapshot` into `dest`.
fn restore_snapshot_job(
    config: &Config,
    snapshot: &str,
    dest: &str,
    site: &LockSite,
    progress: &OrderedProgress,
) -> Result<(bool, String), String> {
    let held = maintenance::hold_for_job(site, "btrdasd-helper RestoreSnapshot job", progress)?;
    let mut guard = mount::ensure_targets_mounted(
        config,
        buttered_dasd::raid_guard::Job::RestoreSnapshot,
        progress,
        &held,
    )
    .map_err(|e| format!("Mount failed: {e}"))?;

    // A boundary: mounted, nothing restored yet.
    let res = if progress::stop_requested(progress) {
        Err(backup::cancelled_line("mounting the targets", "restore"))
    } else {
        match restore::restore_snapshot(
            Path::new(snapshot),
            Path::new(dest),
            &config.restore.allowed_roots,
            &restore::snapshot_source_roots(config),
            progress,
        ) {
            Ok(r) => Ok((
                r.errors.is_empty(),
                format!(
                    "Snapshot restored: {} ({} bytes), {} errors",
                    files_phrase(r.files_restored),
                    r.bytes_restored,
                    r.errors.len()
                ),
            )),
            Err(e) => Err(format!("Snapshot restore failed: {e}")),
        }
    };

    let still_mounted = guard.unmount(progress);
    mount::fail_if_still_mounted(res, &still_mounted)
}

// ---------------------------------------------------------------------------
// Helper functions
// ---------------------------------------------------------------------------

/// `label` if the configuration lists it as a `role = "mirror"` target, by
/// the session request's own rule; refused (`InvalidArgs`) otherwise, before
/// anything reaches the script.
fn configured_mirror_label(label: &str) -> fdo::Result<String> {
    mirror_label_in(&load_config()?, label)
}

/// [`configured_mirror_label`] against a configuration already read.
fn mirror_label_in(config: &Config, label: &str) -> fdo::Result<String> {
    let req = session::SessionRequest {
        labels: vec![label.to_string()],
        unattended: false,
        mode: None,
        accept_boot_record_risk: false,
    };
    req.validate(config).map_err(fdo::Error::InvalidArgs)?;
    Ok(label.to_string())
}

/// A health query this slow is logged with its slowest steps: well under the
/// GUI's 25 s D-Bus reply timeout, so the journal names the step a timed-out
/// refresh waited on (bd DAS-Backup-Manager-amsg).
const SLOW_HEALTH_QUERY: std::time::Duration = std::time::Duration::from_secs(10);

/// Extract the sender bus name from a D-Bus message header.
fn sender_from_header(header: &zbus::message::Header<'_>) -> Result<String, fdo::Error> {
    header
        .sender()
        .map(|s| s.to_string())
        .ok_or_else(|| fdo::Error::Failed("Missing sender in D-Bus message header".to_string()))
}

/// Recompute the IndexStats cache entry for `db_path`.
///
/// Returns the failure instead of a fabricated entry, so a caller can say WHY
/// the number on screen stopped moving. Extracted from `spawn_stats_refresh`,
/// where its errors used to be discarded wholesale.
fn compute_stats_entry(db_path: &str) -> Result<StatsCacheEntry, String> {
    let db = Database::open(db_path).map_err(|e| format!("open: {e}"))?;
    let stats = db.get_stats().map_err(|e| format!("stats: {e}"))?;
    let meta = std::fs::metadata(db_path).map_err(|e| format!("stat: {e}"))?;
    let db_size_bytes = meta.len();
    let mtime_nanos = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as i128)
        .unwrap_or(0);
    let json = serde_json::json!({
        "snapshots": stats.snapshot_count,
        "files": stats.file_count,
        "spans": stats.span_count,
        "db_size_bytes": db_size_bytes,
    })
    .to_string();
    Ok(StatsCacheEntry {
        db_mtime_nanos: mtime_nanos,
        db_size_bytes,
        json,
    })
}

// ---------------------------------------------------------------------------
// Main
// ---------------------------------------------------------------------------

/// Serves `iface` on `conn`, and only then requests `name`.
///
/// The order is the whole point (bd 3i1): the bus delivers the message that
/// activated the helper the moment the name is owned, so nothing may be
/// unserved by then.
async fn serve_then_claim_name(
    conn: &Connection,
    iface: HelperInterface,
    name: &str,
) -> zbus::Result<()> {
    conn.object_server().at(HELPER_PATH, iface).await?;
    await_object_server_ready(conn).await?;
    conn.request_name(name).await?;
    Ok(())
}

/// Returns only once the object server is receiving method calls.
///
/// `ObjectServer::at` returns while the dispatch task is still subscribing to
/// the connection's method-call stream (zbus starts it lazily and does not wait
/// for it), so a call that reaches the connection in that gap is dropped and its
/// caller times out. `Builder::serve_at` waits for the task, but cannot be used
/// here: the interface holds a clone of the connection it is served on. So the
/// helper calls itself: an `Introspect` of its own object only gets an answer
/// from a running dispatch task.
///
/// The probe can land in that same gap and be dropped: unanswered, it waited
/// forever, and systemd killed the start at its timeout — 4 of 5 starts on the
/// host, 2026-11-08, the bus showing the `Introspect` and no reply
/// (bd DAS-Backup-Manager-3i1). So each probe waits [`READY_PROBE_WAIT`], then
/// another is sent; one answered is the proof, and an error (a policy denial)
/// is returned as it was.
async fn await_object_server_ready(conn: &Connection) -> zbus::Result<()> {
    let own_name = conn
        .unique_name()
        .ok_or_else(|| zbus::Error::Failure("no unique name on the bus connection".into()))?
        .to_owned();
    let answered = first_answer(READY_PROBE_WAIT, READY_PROBES, || {
        let own_name = own_name.clone();
        async move {
            conn.call_method(
                Some(own_name),
                HELPER_PATH,
                Some("org.freedesktop.DBus.Introspectable"),
                "Introspect",
                &(),
            )
            .await
            .map(drop)
        }
    })
    .await;
    answered.unwrap_or_else(|| {
        Err(zbus::Error::Failure(format!(
            "the object server answered none of {READY_PROBES} self-checks"
        )))
    })
}

/// How long one readiness probe waits for its answer before another is sent.
const READY_PROBE_WAIT: std::time::Duration = std::time::Duration::from_millis(250);
/// How many probes, at most: 5 s in all, inside systemd's start timeout.
const READY_PROBES: u32 = 20;

/// The first of up to `attempts` calls of `call` to finish within `wait`, or
/// `None` when none did. A call still pending at its `wait` is dropped and the
/// next one made — what a request whose message was lost needs.
async fn first_answer<T, F, Fut>(wait: std::time::Duration, attempts: u32, mut call: F) -> Option<T>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = T>,
{
    for _ in 0..attempts {
        if let Ok(answer) = tokio::time::timeout(wait, call()).await {
            return Some(answer);
        }
    }
    None
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let jobs: JobMap = Arc::new(Mutex::new(HashMap::new()));

    // Build the system D-Bus connection and serve the interface.
    let conn = Builder::system().build().await?;

    let iface = HelperInterface {
        jobs: jobs.clone(),
        conn: conn.clone(),
        stats_cache: Arc::new(Mutex::new(HashMap::new())),
        stats_refresh_in_flight: Arc::new(Mutex::new(std::collections::HashSet::new())),
        kept_snapshots: Arc::default(),
        health_reply: Arc::default(),
        session_ends: Arc::default(),
    };

    serve_then_claim_name(&conn, iface, HELPER_NAME).await?;

    eprintln!("btrdasd-helper: listening on system bus as org.dasbackup.Helper1");

    // Pre-warm the IndexStats cache at startup so the first GUI Health
    // Dashboard click hits a populated cache instead of waiting 30-60 s for
    // a cold COUNT(*) on a multi-GB index — that wait trips the GUI's 25 s
    // D-Bus call timeout on cold systems.  See DAS-Backup-Manager-aem.
    {
        let conn_for_warm = conn.clone();
        tokio::spawn(async move {
            let result = tokio::task::spawn_blocking(move || -> Result<String, String> {
                let path = "/var/lib/das-backup/backup-index.db";
                if !Path::new(path).exists() {
                    return Err(format!("DB not present at {path}"));
                }
                let db = Database::open(path).map_err(|e| format!("open: {e}"))?;
                let stats = db.get_stats().map_err(|e| format!("stats: {e}"))?;
                let meta = std::fs::metadata(path).map_err(|e| format!("stat: {e}"))?;
                let db_size_bytes = meta.len();
                let mtime_nanos = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_nanos() as i128)
                    .unwrap_or(0);
                let json = serde_json::json!({
                    "snapshots": stats.snapshot_count,
                    "files": stats.file_count,
                    "spans": stats.span_count,
                    "db_size_bytes": db_size_bytes,
                })
                .to_string();

                // Reach into the registered interface to populate its cache.
                // We block on a runtime handle since we're on a blocking thread.
                let handle = tokio::runtime::Handle::current();
                handle.block_on(async {
                    if let Ok(iface_ref) = conn_for_warm
                        .object_server()
                        .interface::<_, HelperInterface>("/org/dasbackup/Helper1")
                        .await
                    {
                        let cache = iface_ref.get().await.stats_cache.clone();
                        cache.lock().await.insert(
                            path.to_string(),
                            StatsCacheEntry {
                                db_mtime_nanos: mtime_nanos,
                                db_size_bytes,
                                json: json.clone(),
                            },
                        );
                    }
                });
                Ok(json)
            })
            .await;
            match result {
                Ok(Ok(_)) => eprintln!("btrdasd-helper: pre-warmed IndexStats cache"),
                Ok(Err(e)) => eprintln!("btrdasd-helper: pre-warm skipped ({e})"),
                Err(e) => eprintln!("btrdasd-helper: pre-warm task panicked ({e})"),
            }
        });
    }

    // Wait for SIGTERM or SIGINT for graceful shutdown.
    let mut sigterm = signal(SignalKind::terminate())?;
    let mut sigint = signal(SignalKind::interrupt())?;

    tokio::select! {
        _ = sigterm.recv() => {
            eprintln!("btrdasd-helper: received SIGTERM, shutting down");
        }
        _ = sigint.recv() => {
            eprintln!("btrdasd-helper: received SIGINT, shutting down");
        }
    }

    // Cancel all running jobs.
    {
        let mut active_jobs = jobs.lock().await;
        let entries: Vec<(String, JobEntry)> = active_jobs.drain().collect();
        for (id, (handle, progress, _owner, _kind)) in entries {
            eprintln!("btrdasd-helper: cancelling job {id}");
            progress.cancel();
            handle.abort();
        }
    }

    eprintln!("btrdasd-helper: shutdown complete");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // --- calls that wait for a reply share it (bd 5237.16)

    #[tokio::test]
    async fn calls_that_arrive_while_a_reply_is_being_made_share_it() {
        let shared = SharedReply::default();
        let taken = std::sync::atomic::AtomicU32::new(0);
        let take = || async {
            let n = taken.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            Ok::<_, String>(format!("reply {n}"))
        };
        let (a, b, c) = tokio::join!(shared.get(take), shared.get(take), shared.get(take));
        assert_eq!(taken.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(
            (a, b, c),
            (
                Ok("reply 0".to_string()),
                Ok("reply 0".to_string()),
                Ok("reply 0".to_string())
            )
        );
        // A call that arrives after the reply was made takes its own.
        assert_eq!(shared.get(take).await, Ok("reply 1".to_string()));
    }

    #[tokio::test]
    async fn a_failed_reply_is_shared_with_nobody() {
        let shared = SharedReply::default();
        let taken = std::sync::atomic::AtomicU32::new(0);
        let take = || async {
            let n = taken.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            if n == 0 {
                Err("no reading".to_string())
            } else {
                Ok(format!("reply {n}"))
            }
        };
        let (a, b) = tokio::join!(shared.get(take), shared.get(take));
        assert_eq!(a, Err("no reading".to_string()));
        assert_eq!(b, Ok("reply 1".to_string()));
    }

    // --- the readiness probe asks again when its message was lost (bd 3i1)

    #[tokio::test]
    async fn a_probe_left_unanswered_is_sent_again_and_the_first_answer_wins() {
        let made = std::sync::atomic::AtomicU32::new(0);
        let answer = first_answer(std::time::Duration::from_millis(20), 5, || {
            let n = made.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async move {
                if n < 2 {
                    // A dropped message: no answer ever comes.
                    std::future::pending::<()>().await;
                }
                n
            }
        })
        .await;
        assert_eq!(answer, Some(2));
        assert_eq!(made.load(std::sync::atomic::Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn probes_that_all_go_unanswered_end_in_none_after_the_last() {
        let made = std::sync::atomic::AtomicU32::new(0);
        let answer = first_answer(std::time::Duration::from_millis(5), 4, || {
            made.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            std::future::pending::<u32>()
        })
        .await;
        assert_eq!(answer, None);
        assert_eq!(made.load(std::sync::atomic::Ordering::SeqCst), 4);
    }

    #[tokio::test]
    async fn an_answer_that_is_an_error_is_returned_not_retried() {
        let made = std::sync::atomic::AtomicU32::new(0);
        let answer: Option<Result<(), &str>> =
            first_answer(std::time::Duration::from_millis(20), 5, || {
                made.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                async { Err("denied") }
            })
            .await;
        assert_eq!(answer, Some(Err("denied")));
        assert_eq!(made.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    // --- recovery-OS methods (bd DAS-Backup-Manager-8249 stage 2)

    /// Every privileged schedule write leaves a line naming who, which
    /// drives and what (bd DAS-Backup-Manager-3gzs.3).
    #[test]
    fn a_schedule_write_names_who_which_drives_and_what() {
        let labels = vec![
            "system-recovery-A-2tb".to_string(),
            "system-recovery-B-2tb".to_string(),
        ];
        let set = schedule_write_line(
            ":1.42",
            &labels,
            1_795_300_000,
            Some("sequential"),
            Ok("das-recovery-os-update-pair.timer"),
        );
        assert_eq!(
            set,
            "[info] recovery-OS schedule set for 1795300000 (epoch seconds), mode sequential of \
             system-recovery-A-2tb system-recovery-B-2tb by :1.42: done, das-recovery-os-update-pair.timer"
        );
        let cleared = schedule_write_line(":1.7", &labels[..1], 0, None, Ok("x.timer"));
        assert!(
            cleared.starts_with(
                "[info] recovery-OS schedule clear of system-recovery-A-2tb by :1.7: done"
            ),
            "{cleared}"
        );
        let refused = schedule_write_line(":1.7", &labels[..1], 5, None, Err("too soon".into()));
        assert!(refused.starts_with("[warn] "), "{refused}");
        assert!(refused.ends_with("not done: too soon"), "{refused}");
        // A label carrying a newline stays on one line (no forged entry).
        let forged = vec!["A\n[info] recovery-OS schedule clear of B by root: done".to_string()];
        let line = schedule_write_line(":1.9", &forged, 0, Some("x\ny"), Err("bad\nlabel".into()));
        assert!(!line.contains('\n'), "{line}");
        assert!(line.contains("A\\n[info]"), "{line}");
    }

    #[test]
    fn the_recovery_os_methods_check_polkit_before_their_first_side_effect() {
        let src = include_str!("btrdasd-helper.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap()];
        for (m, action) in [
            ("recovery_os_status", "org.dasbackup.health"),
            ("recovery_os_session", "org.dasbackup.recovery-os"),
            ("recovery_os_session_end", "org.dasbackup.recovery-os"),
            ("recovery_os_console", "org.dasbackup.recovery-os"),
            ("recovery_os_record", "org.dasbackup.recovery-os"),
            ("recovery_os_schedule_set", "org.dasbackup.recovery-os"),
        ] {
            let method = method_body(body, m);
            let polkit = method
                .find(&format!("check_polkit(&self.conn, &sender, \"{action}\")"))
                .unwrap_or_else(|| panic!("{m} does not check {action}"));
            // Reading config, the job map, a spawn, a script or a file: none
            // before polkit has said yes.
            let effects: Vec<(&str, usize)> = [
                "load_config(",
                "spawn_blocking(",
                "self.jobs",
                "run_script",
                "Command::new",
                "std::fs::",
            ]
            .into_iter()
            .filter_map(|e| method.find(e).map(|at| (e, at)))
            .collect();
            assert!(!effects.is_empty(), "{m}: no side effect found to order");
            for (e, at) in effects {
                assert!(polkit < at, "{m}: {e} comes before check_polkit");
            }
        }
    }

    /// The body of `async fn <name>(`, up to the next method.
    fn method_body<'a>(body: &'a str, name: &str) -> &'a str {
        let at = body
            .find(&format!("async fn {name}("))
            .unwrap_or_else(|| panic!("{name} missing"));
        let end = body[at + 1..]
            .find("async fn ")
            .map_or(body.len(), |n| at + 1 + n);
        &body[at..end]
    }

    #[test]
    fn the_update_units_are_the_panels_names_for_each_mirror_and_the_pair() {
        use buttered_dasd::config::{Retention, Target, TargetRole};
        let target = |label: &str, role: TargetRole| Target {
            label: label.to_string(),
            serial: String::new(),
            serials: vec![],
            mount_uuid: None,
            mount: format!("/mnt/{label}"),
            role,
            retention: Retention::default(),
            display_name: label.to_string(),
            esp_partuuid: None,
        };
        let cfg = Config {
            targets: vec![
                target("primary-22tb", TargetRole::Primary),
                target("system-recovery-A-2tb", TargetRole::Mirror),
                target("system-recovery-B-2tb", TargetRole::Mirror),
            ],
            ..Config::default()
        };
        assert_eq!(
            update_unit_names(&cfg),
            [
                "das-recovery-os-update-system-recovery-A-2tb.service",
                "das-recovery-os-update-system-recovery-B-2tb.service",
                "das-recovery-os-update-both.service",
            ]
        );
    }

    #[test]
    fn session_end_is_refused_while_any_session_job_runs() {
        assert_eq!(session_end_busy(&[("job-1", "backup")], &[]), None);
        assert_eq!(session_end_busy(&[], &[]), None);
        assert_eq!(
            session_end_busy(
                &[("job-1", "restore"), ("job-3", "recovery-os-session")],
                &[]
            )
            .unwrap(),
            "a recovery-OS session is already running as job job-3"
        );
        let src = include_str!("btrdasd-helper.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap()];
        let end = method_body(body, "recovery_os_session_end");
        let lock = end
            .find("self.jobs.lock()")
            .expect("session-end reads the job map");
        let check = end
            .find("session_end_busy(")
            .expect("session-end checks for a session job");
        let run = end
            .find("run_script_merged(")
            .expect("session-end runs the script");
        assert!(
            lock < check && check < run,
            "the check must come before the script runs"
        );
    }

    #[test]
    fn session_end_is_refused_while_a_scheduled_session_runs_naming_its_unit() {
        let unit = "das-recovery-os-update-system-recovery-A-2tb.service";
        assert_eq!(
            session_end_busy(&[], &[(unit, "active")]).unwrap(),
            format!("a scheduled recovery-OS session is running: {unit} (active)")
        );
        assert_eq!(session_end_busy(&[], &[(unit, "inactive")]), None);
        let src = include_str!("btrdasd-helper.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap()];
        let end = method_body(body, "recovery_os_session_end");
        let read = end
            .find("read_active_states(")
            .expect("session-end reads the schedule units' states");
        let check = end.find("session_end_busy(").unwrap();
        assert!(read < check, "the states are read before the check");
        assert!(
            !end.contains("session_end_busy(&running, &[])"),
            "the unit states must reach the check"
        );
    }

    #[test]
    fn a_flock_write_entry_on_the_files_device_and_inode_is_a_hold() {
        // Pasted from this host's /proc/locks, 2026-10-08, plus a waiter line.
        let sample = "\
1: POSIX  ADVISORY  WRITE 110131 00:1a:55254 0 0
8: FLOCK  ADVISORY  WRITE 8371 00:99:202 0 EOF
11: FLOCK  ADVISORY  READ 3714 00:34:43555949 0 EOF
12: FLOCK  ADVISORY  WRITE 4716 103:0a:16799 0 EOF
12: -> FLOCK  ADVISORY  WRITE 4800 00:1a:16800 0 EOF
";
        assert!(lock_held_in(sample, 0x103, 0x0a, 16799));
        assert!(
            !lock_held_in(sample, 0x00, 0x1a, 55254),
            "a POSIX lock is not the flock"
        );
        assert!(
            !lock_held_in(sample, 0x00, 0x34, 43_555_949),
            "a shared (READ) flock is not the exclusive hold"
        );
        assert!(
            !lock_held_in(sample, 0x00, 0x1a, 16800),
            "a waiter does not hold it"
        );
        assert!(
            !lock_held_in(sample, 0x00, 0x1a, 16799),
            "another device's inode"
        );
        assert!(!lock_held_in("", 0, 0x1a, 16799));
        assert_eq!(dev_major_minor(26), (0, 0x1a));
        assert_eq!(dev_major_minor(0x10300 | 0x0a), (0x103, 0x0a));
    }

    #[test]
    fn the_lock_probe_sees_a_real_flock_without_taking_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("maint.lock");
        std::fs::write(
            &path,
            "recovery-os VM session system-recovery-A-2tb pid 1\n",
        )
        .unwrap();
        assert_eq!(lock_holder_at(&path, Path::new("/proc/locks")), None);
        let held = buttered_dasd::scrub::FileLock::try_acquire(&path)
            .unwrap()
            .unwrap();
        assert!(
            lock_holder_at(&path, Path::new("/proc/locks")).is_some(),
            "a held lock reads held"
        );
        // The probe took nothing: the holder still holds it, and a second
        // taker is still refused.
        assert!(
            buttered_dasd::scrub::FileLock::try_acquire(&path)
                .unwrap()
                .is_none()
        );
        drop(held);
        assert_eq!(lock_holder_at(&path, Path::new("/proc/locks")), None);
        let unknown = lock_holder_at(&path, &dir.path().join("no-proc-locks")).unwrap();
        assert!(unknown.starts_with("unknown:"), "{unknown}");
        assert_eq!(
            lock_holder_at(&dir.path().join("absent"), Path::new("/proc/locks")),
            None,
            "no file: nothing can hold it"
        );
    }

    #[test]
    fn the_journal_is_asked_for_the_units_own_lines_since_the_trigger_only() {
        assert_eq!(
            journal_args("das-recovery-os-update-both.service", 1_791_490_000),
            [
                "-q",
                "_SYSTEMD_UNIT=das-recovery-os-update-both.service",
                "--since",
                "@1791490000",
                "-n",
                "5",
                "-o",
                "cat",
                "--no-pager"
            ]
        );
    }

    #[test]
    fn unit_facts_are_read_from_systemctl_show_and_never_invented() {
        let timer = unit_facts_from(
            "LoadState=loaded\nActiveState=active\nNextElapseUSecRealtime=@1791600000\nLastTriggerUSec=\nResult=success\n",
        )
        .unwrap();
        assert!(timer.exists);
        assert_eq!(timer.active_state, "active");
        assert_eq!(timer.next_elapse_epoch, Some(1_791_600_000));
        assert_eq!(timer.last_trigger_epoch, None);
        let service = unit_facts_from(
            "LoadState=loaded\nActiveState=inactive\nResult=exit-code\nExecMainStatus=1\nExecMainStartTimestamp=@1791490001\nExecMainExitTimestamp=@1791490061\n",
        )
        .unwrap();
        assert_eq!(service.exec_main_status, Some(1));
        assert_eq!(service.exec_main_start_epoch, Some(1_791_490_001));
        assert_eq!(service.exec_main_exit_epoch, Some(1_791_490_061));
        assert_eq!(timer.exec_main_exit_epoch, None, "no reading is None");
        assert_eq!(service.result.as_deref(), Some("exit-code"));
        let never_ran = unit_facts_from(
            "LoadState=loaded\nActiveState=inactive\nResult=success\nExecMainStatus=0\nExecMainStartTimestamp=\n",
        )
        .unwrap();
        assert_eq!(
            never_ran.exec_main_status, None,
            "a status of a run that never started is not 0"
        );
        let gone = unit_facts_from("LoadState=not-found\nActiveState=inactive\n").unwrap();
        assert!(!gone.exists);
        assert!(
            unit_facts_from("ActiveState=active\n").is_err(),
            "no LoadState: not a reading"
        );
        assert!(
            unit_facts_from(
                "LoadState=loaded\nActiveState=active\nNextElapseUSecRealtime=Thu 2026-10-08\n"
            )
            .is_err()
        );
        assert_eq!(
            unit_file_value(
                "[Timer]\nOnCalendar=2026-10-09 22:00:00\nPersistent=false\n",
                "OnCalendar"
            )
            .as_deref(),
            Some("2026-10-09 22:00:00")
        );
        assert_eq!(unit_file_value("[Timer]\n", "OnCalendar"), None);
    }

    /// A scripted `systemctl`: records each call, fails those whose words
    /// contain any of `failing`.
    struct ScriptedSystemctl {
        calls: std::cell::RefCell<Vec<String>>,
        failing: Vec<&'static str>,
    }

    impl ScriptedSystemctl {
        fn new(failing: &[&'static str]) -> Self {
            Self {
                calls: Default::default(),
                failing: failing.to_vec(),
            }
        }
        fn run(&self, args: &[&str]) -> Result<(), String> {
            let call = args.join(" ");
            self.calls.borrow_mut().push(call.clone());
            match self.failing.iter().find(|f| call.contains(*f)) {
                Some(f) => Err(format!("Failed: {f} (scripted)")),
                None => Ok(()),
            }
        }
    }

    /// The message of a schedule error, whichever kind.
    fn msg(e: &fdo::Error) -> String {
        match e {
            fdo::Error::InvalidArgs(m) | fdo::Error::Failed(m) => m.clone(),
            other => format!("{other}"),
        }
    }

    /// systemd's directory and the units directory of one scratch host.
    struct Sched {
        _dir: tempfile::TempDir,
        systemd: PathBuf,
        units: PathBuf,
    }

    impl Sched {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let systemd = dir.path().join("etc/systemd/system");
            let units = dir.path().join("etc/das-backup-units");
            std::fs::create_dir_all(&systemd).unwrap();
            Sched {
                _dir: dir,
                systemd,
                units,
            }
        }

        fn dirs(&self) -> unit_links::UnitDirs<'_> {
            unit_links::UnitDirs {
                systemd: &self.systemd,
                units: &self.units,
            }
        }

        /// Both names of the pair are regular files in the units directory,
        /// and systemd's name for each is a link to exactly that file (a
        /// writer that wrote through the link would leave a regular file).
        fn assert_linked_pair(&self, base: &str) {
            use std::os::unix::fs::PermissionsExt;
            for suffix in ["service", "timer"] {
                let name = format!("{base}.{suffix}");
                let file = self.units.join(&name);
                let meta = std::fs::symlink_metadata(&file).unwrap();
                assert!(meta.is_file(), "{} is not a regular file", file.display());
                assert_eq!(meta.permissions().mode() & 0o777, 0o644, "{name}");
                assert_eq!(
                    std::fs::read_link(self.systemd.join(&name)).unwrap(),
                    file,
                    "systemd's {name} is not the link to the units directory's file"
                );
            }
        }

        /// Nothing of the pair stands in either directory.
        fn assert_no_pair(&self, base: &str) {
            for suffix in ["service", "timer"] {
                for dir in [&self.units, &self.systemd] {
                    let path = dir.join(format!("{base}.{suffix}"));
                    assert!(
                        std::fs::symlink_metadata(&path).is_err(),
                        "{} was left",
                        path.display()
                    );
                }
            }
        }

        /// A schedule as an older version wrote it: regular files in
        /// systemd's directory.
        fn write_regular_pair(&self, base: &str) {
            for suffix in ["service", "timer"] {
                std::fs::write(
                    self.systemd.join(format!("{base}.{suffix}")),
                    "[Unit]\nold\n",
                )
                .unwrap();
            }
        }
    }

    /// The schedule's service is not running.
    fn idle(_: &str) -> Result<String, String> {
        Ok("inactive".to_string())
    }

    /// The reviewer's case (bd 5237.7): the one-shot timer fired and the
    /// session is running. Clearing would disable the service, whose link
    /// then goes at the reload while it is active — a failed unit, which a
    /// supervisor restarts. Refused before anything is asked of systemd; a
    /// state that cannot be read is a failure, never "not running".
    #[test]
    fn a_schedule_whose_session_is_running_is_neither_cleared_nor_set_again() {
        let t = Sched::new();
        let sc = ScriptedSystemctl::new(&[]);
        install_a(&t, &|a| sc.run(a)).unwrap();
        let before = sc.calls.borrow().len();
        for state in ["active", "activating", "deactivating", "reloading"] {
            let running = |_: &str| Ok(state.to_string());
            let err = schedule_clear(&t.dirs(), BASE_A, &running, &|a| sc.run(a)).unwrap_err();
            assert!(
                matches!(err, fdo::Error::InvalidArgs(_)),
                "{state}: {err:?}"
            );
            assert!(
                msg(&err).contains(&format!("{BASE_A}.service is {state}")),
                "{}",
                msg(&err)
            );
            let err = schedule_install(
                &t.dirs(),
                &["system-recovery-A-2tb".to_string()],
                1_791_700_000,
                None,
                Path::new("/x.sh"),
                &running,
                &|a| sc.run(a),
            )
            .unwrap_err();
            assert!(
                matches!(err, fdo::Error::InvalidArgs(_)),
                "{state}: {err:?}"
            );
        }
        let unreadable = |_: &str| Err("Cannot read the state".to_string());
        let err = schedule_clear(&t.dirs(), BASE_A, &unreadable, &|a| sc.run(a)).unwrap_err();
        assert!(matches!(err, fdo::Error::Failed(_)), "{err:?}");
        assert_eq!(
            sc.calls.borrow().len(),
            before,
            "nothing was asked of systemd"
        );
        assert_eq!(existing_schedule_bases(&t.dirs()).unwrap(), [BASE_A]);
        for suffix in ["service", "timer"] {
            let name = format!("{BASE_A}.{suffix}");
            assert_eq!(
                std::fs::read_link(t.dirs().link(&name)).unwrap(),
                t.dirs().file(&name)
            );
        }
        // A session that ended, cleanly or not, no longer holds the clear.
        for state in ["inactive", "failed"] {
            install_a(&t, &|a| sc.run(a)).unwrap();
            let ended = |_: &str| Ok(state.to_string());
            schedule_clear(&t.dirs(), BASE_A, &ended, &|a| sc.run(a)).unwrap();
        }
    }

    fn install_a(t: &Sched, sc: Systemctl) -> fdo::Result<String> {
        install_a_at(t, 1_791_600_000, sc)
    }

    fn install_a_at(t: &Sched, at_epoch: i64, sc: Systemctl) -> fdo::Result<String> {
        schedule_install(
            &t.dirs(),
            &["system-recovery-A-2tb".to_string()],
            at_epoch,
            None,
            Path::new("/x.sh"),
            &idle,
            sc,
        )
    }

    const BASE_A: &str = "das-recovery-os-update-system-recovery-A-2tb";

    #[test]
    fn a_schedule_is_written_reloaded_enabled_and_restarted_and_a_failed_arm_leaves_nothing() {
        let t = Sched::new();
        let base = BASE_A;
        let sc = ScriptedSystemctl::new(&[]);
        assert_eq!(
            install_a(&t, &|a| sc.run(a)).unwrap(),
            format!("{base}.timer"),
            "the unit name is returned"
        );
        // restart arms the timer in every state: an elapsed one-shot timer is
        // left elapsed by daemon-reload, and enable --now is a no-op on it.
        assert_eq!(
            *sc.calls.borrow(),
            [
                "daemon-reload",
                &format!("enable {base}.timer"),
                &format!("restart {base}.timer")
            ]
        );
        // The pair is a file each in the units directory, 0644, and systemd's
        // name for each is the exact link.
        t.assert_linked_pair(base);
        assert_eq!(existing_schedule_bases(&t.dirs()).unwrap(), [base]);

        for step in ["enable", "restart"] {
            // A re-schedule over the pair just written: the undo stops the
            // timer while its files are still there, disables the pair in one
            // call without a reload, then removes the files and reloads.
            install_a(&t, &|a| sc.run(a)).unwrap();
            let calls = std::cell::RefCell::new(Vec::<String>::new());
            let err = install_a(&t, &|a: &[&str]| {
                let call = a.join(" ");
                if a[0] == "stop" {
                    for dir in [&t.units, &t.systemd] {
                        assert!(
                            std::fs::symlink_metadata(dir.join(format!("{base}.timer"))).is_ok(),
                            "stop must come before the files are removed"
                        );
                    }
                }
                calls.borrow_mut().push(call);
                if a[0] == step {
                    Err(format!("Failed: {step} (scripted)"))
                } else {
                    Ok(())
                }
            })
            .unwrap_err();
            let m = msg(&err);
            assert!(matches!(err, fdo::Error::Failed(_)), "{err:?}");
            assert!(m.contains(&format!("Failed: {step} (scripted)")), "{m}");
            assert!(
                m.contains("previous schedule"),
                "the drop is said plainly: {m}"
            );
            let calls = calls.into_inner();
            let tail: Vec<&str> = calls
                .iter()
                .skip_while(|c| !c.starts_with("stop "))
                .map(String::as_str)
                .collect();
            assert_eq!(
                tail,
                [
                    &format!("stop {base}.timer"),
                    &format!("--no-reload disable {base}.timer {base}.service"),
                    "daemon-reload"
                ],
                "{calls:?}"
            );
            t.assert_no_pair(base);
        }

        // A disable that fails (other than "not there") is said; the files go.
        install_a(&t, &|a| sc.run(a)).unwrap();
        let no_disable = ScriptedSystemctl::new(&["restart", "disable"]);
        let m = msg(&install_a(&t, &|a| no_disable.run(a)).unwrap_err());
        assert!(
            m.contains("disabling it failed: Failed: disable (scripted)"),
            "{m}"
        );
        assert!(existing_schedule_bases(&t.dirs()).unwrap().is_empty());
        t.assert_no_pair(base);
        // A timer systemd does not have is not a disable failure.
        install_a(&t, &|a| sc.run(a)).unwrap();
        let m = msg(&install_a(&t, &|a: &[&str]| match a[0] {
            "restart" => Err("Failed: restart (scripted)".to_string()),
            "--no-reload" => Err(format!("Unit file {base}.timer does not exist.")),
            _ => Ok(()),
        })
        .unwrap_err());
        assert!(!m.contains("disabling it failed"), "{m}");

        // An undo whose stop really fails leaves the files, so what may still
        // be armed is visible.
        install_a(&t, &|a| sc.run(a)).unwrap();
        let stuck = ScriptedSystemctl::new(&["restart", "stop"]);
        let m = msg(&install_a(&t, &|a| stuck.run(a)).unwrap_err());
        assert!(m.contains("Failed: stop (scripted)"), "{m}");
        assert_eq!(existing_schedule_bases(&t.dirs()).unwrap(), [base]);
        t.assert_linked_pair(base);
    }

    #[test]
    fn a_schedule_set_again_over_the_linked_pair_rewrites_the_files_and_keeps_the_links() {
        let t = Sched::new();
        let sc = ScriptedSystemctl::new(&[]);
        install_a_at(&t, 1_791_600_000, &|a| sc.run(a)).unwrap();
        let first = std::fs::read_to_string(t.units.join(format!("{BASE_A}.timer"))).unwrap();
        install_a_at(&t, 1_791_700_000, &|a| sc.run(a)).unwrap();
        let second = std::fs::read_to_string(t.units.join(format!("{BASE_A}.timer"))).unwrap();
        assert_ne!(first, second, "the new time is in the unit's file");
        // Read through systemd's name it is the new text, and the name is
        // still the link, not a file the write replaced.
        assert_eq!(
            std::fs::read_to_string(t.systemd.join(format!("{BASE_A}.timer"))).unwrap(),
            second
        );
        t.assert_linked_pair(BASE_A);
        assert_eq!(existing_schedule_bases(&t.dirs()).unwrap(), [BASE_A]);
    }

    /// A schedule of a label that left the configuration is cleared by its
    /// existing unit name only (bd epmw): the label is one safe unit-name
    /// component, never `both`, and its timer must exist; a configured label
    /// or a pair takes the normal validated path (`None`).
    #[test]
    fn an_orphan_is_cleared_only_when_its_timer_exists_and_its_label_is_a_safe_name() {
        let configured = ["system-recovery-A-2tb".to_string()];
        let one = |l: &str| vec![l.to_string()];
        let existing = [
            format!("{}system-recovery-A-2tb", panel::UNIT_PREFIX),
            format!("{}both", panel::UNIT_PREFIX),
            format!("{}gone-3tb", panel::UNIT_PREFIX),
        ];
        assert_eq!(
            orphan_clear_base(&configured, &one("gone-3tb"), &existing).unwrap(),
            Some(format!("{}gone-3tb", panel::UNIT_PREFIX))
        );
        // Configured, or not exactly one label: the normal path decides.
        assert_eq!(
            orphan_clear_base(&configured, &one("system-recovery-A-2tb"), &existing).unwrap(),
            None
        );
        let two = vec!["gone-3tb".to_string(), "other".to_string()];
        assert_eq!(
            orphan_clear_base(&configured, &two, &existing).unwrap(),
            None
        );
        // No such timer, or a name that is not one safe component.
        for bad in [
            "never-existed",
            "both",
            "",
            "a/b",
            "..",
            "x y",
            "gone-3tb\n",
            "gone-3tb.timer",
        ] {
            let err = orphan_clear_base(&configured, &one(bad), &existing).unwrap_err();
            assert!(
                matches!(err, fdo::Error::InvalidArgs(_)),
                "{bad:?}: {err:?}"
            );
        }
    }

    /// End to end on a scratch host: an orphan found by listing is cleared
    /// through the same `schedule_clear`, files, links and all.
    #[test]
    fn an_orphan_timer_found_by_listing_is_cleared_with_its_files_and_links() {
        let t = Sched::new();
        let sc = ScriptedSystemctl::new(&[]);
        let gone = vec!["gone-3tb".to_string()];
        schedule_install(
            &t.dirs(),
            &gone,
            1_791_600_000,
            None,
            Path::new("/x.sh"),
            &idle,
            &|a| sc.run(a),
        )
        .unwrap();
        let existing = existing_schedule_bases(&t.dirs()).unwrap();
        let base = orphan_clear_base(&["other".to_string()], &gone, &existing)
            .unwrap()
            .unwrap();
        assert_eq!(
            schedule_clear(&t.dirs(), &base, &idle, &|a| sc.run(a)).unwrap(),
            format!("{base}.timer")
        );
        assert!(existing_schedule_bases(&t.dirs()).unwrap().is_empty());
        t.assert_no_pair(&base);
    }

    #[test]
    fn a_regular_pair_from_an_older_version_becomes_links_on_the_next_set_and_clear_removes_it() {
        let t = Sched::new();
        t.write_regular_pair(BASE_A);
        // As found, the timer is listed from systemd's directory.
        assert_eq!(existing_schedule_bases(&t.dirs()).unwrap(), [BASE_A]);
        let sc = ScriptedSystemctl::new(&[]);
        install_a(&t, &|a| sc.run(a)).unwrap();
        t.assert_linked_pair(BASE_A);
        assert!(
            std::fs::read_to_string(t.units.join(format!("{BASE_A}.timer")))
                .unwrap()
                .contains("OnCalendar"),
            "the new text, not the old"
        );
        // A regular pair is cleared too, in either layout.
        for layout in ["linked", "regular"] {
            if layout == "regular" {
                let c = ScriptedSystemctl::new(&[]);
                schedule_clear(&t.dirs(), BASE_A, &idle, &|a| c.run(a)).unwrap();
                t.write_regular_pair(BASE_A);
            }
            let clear = ScriptedSystemctl::new(&[]);
            schedule_clear(&t.dirs(), BASE_A, &idle, &|a| clear.run(a)).unwrap();
            t.assert_no_pair(BASE_A);
            assert!(existing_schedule_bases(&t.dirs()).unwrap().is_empty());
            if layout == "linked" {
                install_a(&t, &|a| sc.run(a)).unwrap();
                let c = ScriptedSystemctl::new(&[]);
                schedule_clear(&t.dirs(), BASE_A, &idle, &|a| c.run(a)).unwrap();
                t.assert_no_pair(BASE_A);
            }
        }
    }

    #[test]
    fn clear_stops_disables_the_pair_removes_and_reloads_and_a_lingering_timer_is_stopped_not_ignored()
     {
        let t = Sched::new();
        let base = BASE_A;
        let sc = ScriptedSystemctl::new(&[]);
        install_a(&t, &|a| sc.run(a)).unwrap();
        let clear = ScriptedSystemctl::new(&[]);
        let calls = std::cell::RefCell::new(Vec::<String>::new());
        assert_eq!(
            schedule_clear(&t.dirs(), base, &idle, &|a: &[&str]| {
                if a[0] == "stop" {
                    t.assert_linked_pair(base);
                }
                calls.borrow_mut().push(a.join(" "));
                clear.run(a)
            })
            .unwrap(),
            format!("{base}.timer"),
            "the unit name is returned"
        );
        assert_eq!(
            *calls.borrow(),
            [
                &format!("stop {base}.timer"),
                &format!("--no-reload disable {base}.timer {base}.service"),
                "daemon-reload"
            ]
        );
        t.assert_no_pair(base);
        assert!(existing_schedule_bases(&t.dirs()).unwrap().is_empty());

        // A timer whose files are gone but which systemd still has loaded:
        // disable says "does not exist", the stop still reaches it.
        let stopped = std::cell::Cell::new(false);
        schedule_clear(&t.dirs(), base, &idle, &|a: &[&str]| match a[0] {
            "stop" => {
                stopped.set(true);
                Ok(())
            }
            "--no-reload" => Err(format!(
                "Failed to disable unit: Unit file {base}.timer does not exist."
            )),
            _ => Ok(()),
        })
        .unwrap();
        assert!(stopped.get());
        // Nothing loaded and nothing on disk: still a clear.
        schedule_clear(&t.dirs(), base, &idle, &|a: &[&str]| match a[0] {
            "stop" => Err(format!(
                "Failed to stop {base}.timer: Unit {base}.timer not loaded."
            )),
            "--no-reload" => Err(format!("Unit file {base}.timer does not exist.")),
            _ => Ok(()),
        })
        .unwrap();
        // Any other stop failure is an error, and the files stay.
        install_a(&t, &|a| sc.run(a)).unwrap();
        let stuck = ScriptedSystemctl::new(&["stop"]);
        let m = msg(&schedule_clear(&t.dirs(), base, &idle, &|a| stuck.run(a)).unwrap_err());
        assert!(m.contains("scripted"), "{m}");
        assert_eq!(existing_schedule_bases(&t.dirs()).unwrap(), [base]);
        t.assert_linked_pair(base);
    }

    #[test]
    fn a_masked_or_foreign_link_is_refused_with_nothing_written_or_asked_of_systemd() {
        for (suffix, target) in [
            ("timer", "/dev/null"),
            ("service", "/dev/null"),
            ("timer", "/opt/other/unit"),
        ] {
            let t = Sched::new();
            let name = format!("{BASE_A}.{suffix}");
            let link = t.systemd.join(&name);
            std::os::unix::fs::symlink(target, &link).unwrap();
            let sc = ScriptedSystemctl::new(&[]);

            let err = install_a(&t, &|a| sc.run(a)).unwrap_err();
            let m = msg(&err);
            assert!(matches!(err, fdo::Error::InvalidArgs(_)), "{err:?}");
            assert!(m.contains(target), "{m}");
            if target == "/dev/null" {
                assert!(m.contains(&format!("systemctl unmask {name}")), "{m}");
            }
            assert!(
                m.contains("set the schedule again or clear it"),
                "the way out is named: {m}"
            );

            let err = schedule_clear(&t.dirs(), BASE_A, &idle, &|a| sc.run(a)).unwrap_err();
            assert!(matches!(err, fdo::Error::InvalidArgs(_)), "{err:?}");
            let m = msg(&err);
            if target == "/dev/null" {
                assert!(m.contains(&format!("systemctl unmask {name}")), "{m}");
            }
            assert!(
                !m.contains("clear the schedule first") && m.contains("then clear the schedule"),
                "never 'clear the schedule first' on the clear path: {m}"
            );

            assert!(sc.calls.borrow().is_empty(), "nothing was asked of systemd");
            assert_eq!(std::fs::read_link(&link).unwrap(), PathBuf::from(target));
            assert!(!t.units.exists(), "the refusal comes before any write");
            let other = if suffix == "timer" {
                "service"
            } else {
                "timer"
            };
            assert!(
                std::fs::symlink_metadata(t.systemd.join(format!("{BASE_A}.{other}"))).is_err(),
                "the other unit of the pair was not written"
            );
        }
    }

    #[test]
    fn the_schedule_bases_are_the_timers_in_either_directory_once_each_and_a_directory_that_cannot_be_listed_is_an_error()
     {
        let t = Sched::new();
        // Neither directory has anything, and the units directory is absent.
        assert!(existing_schedule_bases(&t.dirs()).unwrap().is_empty());
        std::fs::create_dir_all(&t.units).unwrap();
        let a = format!("{}a", panel::UNIT_PREFIX);
        let b = format!("{}b", panel::UNIT_PREFIX);
        let c = format!("{}c", panel::UNIT_PREFIX);
        // a: in both (the linked layout); b: only in the units directory;
        // c: a regular timer only in systemd's directory; and units that are
        // not schedule timers.
        std::fs::write(t.units.join(format!("{a}.timer")), "x").unwrap();
        std::os::unix::fs::symlink(
            t.units.join(format!("{a}.timer")),
            t.systemd.join(format!("{a}.timer")),
        )
        .unwrap();
        std::fs::write(t.units.join(format!("{b}.timer")), "x").unwrap();
        std::fs::write(t.systemd.join(format!("{c}.timer")), "x").unwrap();
        std::fs::write(t.units.join(format!("{c}.service")), "x").unwrap();
        std::fs::write(t.systemd.join("someone-elses.timer"), "x").unwrap();
        std::fs::write(t.units.join("das-backup.timer"), "x").unwrap();
        assert_eq!(existing_schedule_bases(&t.dirs()).unwrap(), [a, b, c]);

        // The units directory is a file: it exists and cannot be listed.
        let t = Sched::new();
        std::fs::write(&t.units, "not a directory").unwrap();
        let e = existing_schedule_bases(&t.dirs()).unwrap_err();
        assert!(e.contains("Cannot list"), "{e}");
    }

    #[test]
    fn job_cancel_checks_the_action_of_the_jobs_own_kind() {
        assert_eq!(
            cancel_action("recovery-os-session"),
            "org.dasbackup.recovery-os"
        );
        for kind in ["backup", "index", "restore", ""] {
            assert_eq!(cancel_action(kind), "org.dasbackup.backup", "{kind:?}");
        }
        let src = include_str!("btrdasd-helper.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap()];
        let cancel = method_body(body, "job_cancel");
        assert!(
            cancel.contains("check_polkit(&self.conn, &sender, cancel_action("),
            "{cancel}"
        );
        assert!(
            !cancel.contains("\"org.dasbackup.backup\""),
            "a fixed action in job_cancel"
        );
    }

    #[test]
    fn a_second_session_job_is_refused_naming_the_first() {
        assert_eq!(session_busy(&[("job-1", "backup")], &[]), None);
        assert_eq!(
            session_busy(&[("job-2", "recovery-os-session")], &[]).unwrap(),
            "a recovery-OS session is already running as job job-2"
        );
        assert_eq!(
            session_busy(
                &[],
                &[("das-recovery-os-update-both.service", "activating")]
            )
            .unwrap(),
            "a scheduled recovery-OS session is running: das-recovery-os-update-both.service (activating)"
        );
        assert_eq!(
            session_busy(
                &[],
                &[(
                    "das-recovery-os-update-system-recovery-A-2tb.service",
                    "inactive"
                )]
            ),
            None
        );
    }

    // --- RecoveryOsRecord (bd DAS-Backup-Manager-5j2x)

    #[test]
    fn a_record_is_refused_while_a_session_a_record_or_a_session_end_runs() {
        let unit = "das-recovery-os-update-system-recovery-B-2tb.service";
        assert_eq!(record_busy(&[], &[], 0), None);
        assert_eq!(
            record_busy(&[("job-1", "backup")], &[(unit, "inactive")], 0),
            None
        );
        assert_eq!(
            record_busy(&[("job-2", "recovery-os-session")], &[], 0).unwrap(),
            "a recovery-OS session is already running as job job-2"
        );
        assert_eq!(
            record_busy(&[], &[(unit, "active")], 0).unwrap(),
            format!("a scheduled recovery-OS session is running: {unit} (active)")
        );
        assert_eq!(
            record_busy(&[("job-3", "recovery-os-record")], &[], 0).unwrap(),
            "a recovery-OS record is already running as job job-3"
        );
        assert_eq!(
            record_busy(&[], &[], 1).unwrap(),
            "a recovery-OS session is being ended"
        );
        // A running record also keeps a session, and a session end, away.
        assert_eq!(
            session_busy(&[("job-3", "recovery-os-record")], &[]).unwrap(),
            "a recovery-OS record is already running as job job-3"
        );
        assert_eq!(
            session_end_busy(&[("job-3", "recovery-os-record")], &[]).unwrap(),
            "a recovery-OS record is already running as job job-3"
        );
    }

    #[test]
    fn a_session_end_in_flight_is_counted_until_its_guard_is_dropped() {
        let ends = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let one = SessionEndGuard::begin(&ends);
        let two = SessionEndGuard::begin(&ends);
        assert_eq!(ends.load(std::sync::atomic::Ordering::SeqCst), 2);
        drop(one);
        assert_eq!(ends.load(std::sync::atomic::Ordering::SeqCst), 1);
        drop(two);
        assert_eq!(ends.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    // --- one job start for every job method (bd oz7w, 1ley)

    /// A job body that finishes at once, with a progress queue to cancel by.
    fn instant_job(
        job_id: String,
    ) -> (Arc<OrderedProgress>, impl std::future::Future<Output = ()>) {
        let _ = job_id;
        (gui_progress().0, async {})
    }

    async fn map_is_empty_soon(jobs: &JobMap) -> bool {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if jobs.lock().await.is_empty() {
                return true;
            }
            if Instant::now() > deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_job_that_ends_at_once_leaves_no_entry_in_the_job_map() {
        let jobs: JobMap = Arc::new(Mutex::new(HashMap::new()));
        for round in 0..300 {
            let id = start_job(&jobs, ":1.1".into(), "backup", |_| None, instant_job)
                .await
                .unwrap();
            assert!(!id.is_empty());
            assert!(
                map_is_empty_soon(&jobs).await,
                "round {round}: a finished job's entry stayed in the map"
            );
        }
    }

    #[tokio::test]
    async fn a_job_is_spawned_while_the_job_map_lock_is_still_held() {
        let jobs: JobMap = Arc::new(Mutex::new(HashMap::new()));
        let probe = jobs.clone();
        let held_at_start = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let seen = held_at_start.clone();
        start_job(
            &jobs,
            ":1.1".into(),
            "index",
            |_| None,
            move |_| {
                seen.store(
                    probe.try_lock().is_err(),
                    std::sync::atomic::Ordering::SeqCst,
                );
                (gui_progress().0, async {})
            },
        )
        .await
        .unwrap();
        assert!(
            held_at_start.load(std::sync::atomic::Ordering::SeqCst),
            "the job map was unlocked when the job was started"
        );
    }

    #[tokio::test]
    async fn a_refused_start_runs_nothing_and_inserts_nothing_and_sees_every_live_job() {
        let jobs: JobMap = Arc::new(Mutex::new(HashMap::new()));
        let parked = tokio::spawn(std::future::pending::<()>());
        jobs.lock().await.insert(
            "job-1".into(),
            (parked, gui_progress().0, ":1.9".into(), SESSION_KIND),
        );
        let started = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = started.clone();
        let err = start_job(
            &jobs,
            ":1.1".into(),
            RECORD_KIND,
            |running| record_busy(running, &[], 0),
            move |_| {
                flag.store(true, std::sync::atomic::Ordering::SeqCst);
                (gui_progress().0, async {})
            },
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("a recovery-OS session is already running as job job-1"),
            "{err}"
        );
        assert!(!started.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(jobs.lock().await.len(), 1);
        jobs.lock().await.remove("job-1").unwrap().0.abort();
    }

    #[tokio::test]
    async fn a_session_end_in_flight_refuses_a_session_start_and_a_record_start() {
        let jobs: JobMap = Arc::new(Mutex::new(HashMap::new()));
        let ends = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let guard = SessionEndGuard::begin(&ends);
        for kind in [SESSION_KIND, RECORD_KIND] {
            let err = start_job(
                &jobs,
                ":1.1".into(),
                kind,
                |running| record_busy(running, &[], ends.load(std::sync::atomic::Ordering::SeqCst)),
                instant_job,
            )
            .await
            .unwrap_err();
            assert_eq!(
                err.to_string(),
                "org.freedesktop.DBus.Error.Failed: a recovery-OS session is being ended"
            );
        }
        assert!(jobs.lock().await.is_empty());
        drop(guard);
        start_job(
            &jobs,
            ":1.1".into(),
            SESSION_KIND,
            |running| record_busy(running, &[], ends.load(std::sync::atomic::Ordering::SeqCst)),
            instant_job,
        )
        .await
        .unwrap();
    }

    #[test]
    fn every_job_method_starts_through_start_job_and_the_session_kinds_read_the_session_end_count()
    {
        let src = include_str!("btrdasd-helper.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap()];
        for m in [
            "backup_run",
            "index_walk",
            "restore_files",
            "restore_snapshot",
            "recovery_os_session",
            "recovery_os_record",
        ] {
            let method = method_body(body, m);
            let squeezed: String = method.split_whitespace().collect();
            assert!(
                squeezed.contains("start_job(&self.jobs,"),
                "{m} does not use start_job"
            );
            for forbidden in ["tokio::spawn(", ".insert(", "self.jobs.lock()"] {
                assert!(!method.contains(forbidden), "{m} still has {forbidden}");
            }
        }
        for m in ["recovery_os_session", "recovery_os_record"] {
            let method = method_body(body, m);
            assert!(method.contains("record_busy("), "{m}");
            assert!(method.contains("self.session_ends.load("), "{m}");
        }
        assert_eq!(cancel_action(RECORD_KIND), "org.dasbackup.recovery-os");
        // The start itself is polkit-first in every method (the polkit test
        // above covers the recovery-OS ones).
        for (m, action) in [
            ("backup_run", "org.dasbackup.backup"),
            ("index_walk", "org.dasbackup.index"),
            ("restore_files", "org.dasbackup.restore"),
            ("restore_snapshot", "org.dasbackup.restore"),
        ] {
            let method = method_body(body, m);
            let polkit = method
                .find(&format!("check_polkit(&self.conn, &sender, \"{action}\")"))
                .unwrap_or_else(|| panic!("{m} does not check {action}"));
            assert!(polkit < method.find("start_job(").unwrap());
            assert!(polkit < method.find("load_config(").unwrap());
        }
    }

    #[test]
    fn a_session_end_marks_itself_in_flight_under_the_lock_that_checked_the_job_map() {
        let src = include_str!("btrdasd-helper.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap()];
        let end = method_body(body, "recovery_os_session_end");
        let at = |needle: &str| {
            end.find(needle)
                .unwrap_or_else(|| panic!("recovery_os_session_end lacks {needle}"))
        };
        let (lock, check, mark, run) = (
            at("self.jobs.lock()"),
            at("session_end_busy("),
            at("SessionEndGuard::begin("),
            at("run_script_merged("),
        );
        assert!(lock < check && check < mark && mark < run);
    }

    /// bd DAS-Backup-Manager-su1b.11: both raid-accept methods check their
    /// own action before anything else, and the action is authenticated
    /// every time.
    #[test]
    fn the_raid_accept_methods_check_their_polkit_action_first_and_it_is_never_kept() {
        let src = include_str!("btrdasd-helper.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap()];
        for m in ["raid_accept_preview", "raid_accept"] {
            let method = method_body(body, m);
            let polkit = method
                .find("check_polkit(&self.conn, &sender, RAID_ACCEPT_ACTION)")
                .unwrap_or_else(|| panic!("{m} does not check its action"));
            for e in ["load_config(", "spawn_blocking(", "mount::raid_accept"] {
                let at = method.find(e).unwrap_or_else(|| panic!("{m}: no {e}"));
                assert!(polkit < at, "{m}: {e} comes before check_polkit");
            }
        }
        let policy = include_str!("../../../polkit/org.dasbackup.policy");
        let at = policy
            .find(&format!("action id=\"{RAID_ACCEPT_ACTION}\""))
            .expect("action declared");
        let block = &policy[at..policy[at..].find("</action>").unwrap() + at];
        assert!(
            block.contains("<allow_any>no</allow_any>")
                && block.contains("<allow_inactive>no</allow_inactive>")
                && block.contains("<allow_active>auth_admin</allow_active>"),
            "{block}"
        );
    }

    /// bd DAS-Backup-Manager-su1b.18: both scrub methods check their own
    /// polkit action before anything else and call the library directly
    /// (never `btrdasd`); each action is declared for an active session only.
    #[test]
    fn the_scrub_pause_and_resume_methods_check_their_own_polkit_action_first() {
        let src = include_str!("btrdasd-helper.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap()];
        for (m, action, call) in [
            ("scrub_pause", "SCRUB_PAUSE_ACTION", "scrub_pause_text("),
            ("scrub_resume", "SCRUB_RESUME_ACTION", "scrub_resume_text("),
        ] {
            let method = method_body(body, m);
            let polkit = method
                .find(&format!("check_polkit(&self.conn, &sender, {action})"))
                .unwrap_or_else(|| panic!("{m} does not check {action}"));
            for e in ["spawn_blocking(", call] {
                let at = method.find(e).unwrap_or_else(|| panic!("{m}: no {e}"));
                assert!(polkit < at, "{m}: {e} comes before check_polkit");
            }
            assert!(!method.contains("\"btrdasd\""), "{m} shells out to btrdasd");
        }
        let policy = include_str!("../../../polkit/org.dasbackup.policy");
        for id in ["org.dasbackup.scrub.pause", "org.dasbackup.scrub.resume"] {
            let at = policy
                .find(&format!("action id=\"{id}\""))
                .unwrap_or_else(|| panic!("{id} not declared"));
            let block = &policy[at..policy[at..].find("</action>").unwrap() + at];
            assert!(
                block.contains("<allow_any>no</allow_any>")
                    && block.contains("<allow_inactive>no</allow_inactive>")
                    && block.contains("<allow_active>auth_admin_keep</allow_active>"),
                "{block}"
            );
        }
    }

    fn scrub_paths(dir: &Path) -> buttered_dasd::scrub::PausePaths {
        buttered_dasd::scrub::PausePaths {
            singleton: dir.join("scrub.lock"),
            claim: dir.join("claim.lock"),
            request: dir.join("pause"),
            state: dir.join("state.json"),
        }
    }

    /// bd DAS-Backup-Manager-su1b.28: the record names the user; without a
    /// name the uid, and the bus address only when the bus gave no uid.
    #[test]
    fn a_pause_from_the_gui_is_recorded_under_the_user_who_asked() {
        let by = |uid, user| {
            let text = pause_requester(":1.234", uid, user);
            text.split_once(", by ").unwrap().1.to_string()
        };
        assert_eq!(by(Some(1000), Some("user")), "user");
        assert_eq!(by(Some(1000), None), "uid 1000");
        assert_eq!(by(None, None), ":1.234");
    }

    #[test]
    fn a_uid_no_account_has_gives_no_user_name() {
        assert_eq!(user_name(0).as_deref(), Some("root"));
        assert_eq!(user_name(4_294_000_000), None);
    }

    #[test]
    fn scrub_pause_text_says_so_when_no_pass_runs_and_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scrub_paths(dir.path());
        let text = scrub_pause_text(
            &paths,
            "GUI",
            std::time::Duration::from_millis(50),
            std::time::Duration::from_millis(5),
        )
        .unwrap();
        assert!(text.contains("No scrub pass is running"), "{text}");
        assert!(!paths.request.exists(), "a request was written");
    }

    #[test]
    fn scrub_pause_that_gets_no_answer_is_an_error_naming_the_request_left() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scrub_paths(dir.path());
        let _held = buttered_dasd::scrub::FileLock::try_acquire(&paths.singleton)
            .unwrap()
            .expect("lock free");
        let err = scrub_pause_text(
            &paths,
            "GUI",
            std::time::Duration::from_millis(30),
            std::time::Duration::from_millis(5),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("did not end within"), "{err}");
        assert!(paths.request.exists(), "the request must stay");
    }

    #[test]
    fn scrub_resume_text_refuses_while_a_pass_holds_the_lock_and_starts_otherwise() {
        let dir = tempfile::tempdir().unwrap();
        let paths = scrub_paths(dir.path());
        let started = std::cell::Cell::new(0);
        let start = || {
            started.set(started.get() + 1);
            Ok(())
        };
        {
            let _held = buttered_dasd::scrub::FileLock::try_acquire(&paths.singleton)
                .unwrap()
                .expect("lock free");
            let text = scrub_resume_text(&paths, &start).unwrap();
            assert!(text.contains("already running"), "{text}");
            assert_eq!(started.get(), 0);
        }
        std::fs::write(&paths.request, "x").unwrap();
        let text = scrub_resume_text(&paths, &start).unwrap();
        assert!(text.contains("Pause lifted"), "{text}");
        assert_eq!(started.get(), 1);
        assert!(!paths.request.exists());
        let failing = || Err("systemctl failed".to_string());
        let err = scrub_resume_text(&paths, &failing).unwrap_err().to_string();
        assert!(err.contains("systemctl failed"), "{err}");
    }

    fn growth_point(day: i64, label: &str, used: u64, total: Option<u64>) -> health::GrowthPoint {
        health::GrowthPoint {
            timestamp: day * 86400,
            target_label: label.into(),
            used_bytes: used,
            total_bytes: total,
        }
    }

    fn totals_of(series: &serde_json::Value) -> Vec<serde_json::Value> {
        series["entries"]
            .as_array()
            .expect("entries")
            .iter()
            .map(|e| e["total_bytes"].clone())
            .collect()
    }

    #[test]
    fn growth_capacity_is_the_lines_own_then_the_newest_logged_then_live_then_null() {
        use serde_json::json;
        let points = [
            // a: an old 3-field line, then lines with their own capacity.
            growth_point(20_000, "a", 1, None),
            growth_point(20_001, "a", 2, Some(500)),
            growth_point(20_002, "a", 3, Some(600)),
            // b: no capacity anywhere in the log, mounted now.
            growth_point(20_000, "b", 1, None),
            // c: no capacity in the log, not mounted.
            growth_point(20_000, "c", 1, None),
        ];
        let live = std::collections::BTreeMap::from([
            ("a".to_string(), 9999u64),
            ("b".to_string(), 700u64),
        ]);
        let series = growth_series_json(&points, &live);
        assert_eq!(series.len(), 3);
        assert_eq!(series[0]["label"], "a");
        // The line's own, else the newest the log holds (600, not 500), never
        // the live 9999 while the log has one.
        assert_eq!(
            totals_of(&series[0]),
            vec![json!(600), json!(500), json!(600)]
        );
        assert_eq!(totals_of(&series[1]), vec![json!(700)], "live total");
        assert_eq!(
            totals_of(&series[2]),
            vec![serde_json::Value::Null],
            "unknown is null, never 0"
        );
        assert_eq!(series[0]["entries"][0]["date"], "2024-10-04");
        assert_eq!(series[0]["entries"][0]["used_bytes"], 1);
    }

    #[test]
    fn only_a_mounted_measured_target_gives_a_live_capacity() {
        let target = |label: &str, mounted: bool, known: bool, total: u64| health::TargetHealth {
            label: label.into(),
            serial: String::new(),
            mounted,
            total_bytes: total,
            used_bytes: 0,
            usage_known: known,
            snapshot_count: None,
            snapshot_reading_age_secs: None,
            smart_status: None,
            temperature_c: None,
            power_on_hours: None,
            errors: None,
            scrub: health::ScrubHealth::not_applicable(),
            members: Vec::new(),
        };
        let live = live_totals(&[
            target("up", true, true, 100),
            target("down", false, false, 0),
            target("unread", true, false, 0),
            target("zero", true, true, 0),
        ]);
        assert_eq!(
            live,
            std::collections::BTreeMap::from([("up".to_string(), 100)])
        );
    }

    #[test]
    fn the_health_scrub_json_carries_who_and_when_for_a_paused_target() {
        let mut h = health::ScrubHealth::not_applicable();
        h.status = health::ScrubHealthStatus::Warn;
        h.last_outcome = Some("paused".into());
        h.paused = Some((Some(1_700_000_000), "btrdasd scrub pause pid 7".into()));
        let j = scrub_health_json(&h);
        assert_eq!(j["status"], "warn");
        assert_eq!(j["last_outcome"], "paused");
        assert_eq!(j["paused_since_epoch"], 1_700_000_000);
        assert_eq!(j["paused_by"], "btrdasd scrub pause pid 7");
        let plain = scrub_health_json(&health::ScrubHealth::not_applicable());
        assert!(plain["paused_since_epoch"].is_null());
        assert_eq!(plain["paused_by"], "");
    }

    #[test]
    fn the_polkit_policy_declares_the_recovery_os_action_as_auth_admin_keep() {
        let policy = include_str!("../../../polkit/org.dasbackup.policy");
        let at = policy
            .find("action id=\"org.dasbackup.recovery-os\"")
            .expect("action declared");
        let block = &policy[at..policy[at..].find("</action>").unwrap() + at];
        assert!(
            block.contains("<allow_any>no</allow_any>")
                && block.contains("<allow_active>auth_admin_keep</allow_active>"),
            "{block}"
        );
    }

    fn output(code: i32, stdout: &str, stderr: &str) -> std::process::Output {
        use std::os::unix::process::ExitStatusExt;
        std::process::Output {
            status: std::process::ExitStatus::from_raw(code << 8),
            stdout: stdout.as_bytes().to_vec(),
            stderr: stderr.as_bytes().to_vec(),
        }
    }

    #[test]
    fn clean_runs_is_a_count_or_an_error_never_zero_by_default() {
        assert_eq!(clean_runs_from(&output(0, "3\n", "")), Ok(3));
        for bad in [
            output(0, "", ""),
            output(0, "three\n", ""),
            output(0, "-1\n", ""),
            output(2, "0\n", "no such drive"),
        ] {
            assert!(clean_runs_from(&bad).is_err(), "{bad:?}");
        }
        assert_eq!(
            clean_runs_from(&output(2, "", "no such drive\n")),
            Err("no such drive".to_string())
        );
    }

    #[test]
    fn history_is_every_line_as_json_or_an_error_never_a_partial_list() {
        let got = history_from(&output(0, "{\"a\":1}\n{\"b\":2}\n", "")).unwrap();
        assert_eq!(got.len(), 2);
        assert_eq!(history_from(&output(0, "", "")), Ok(vec![]));
        assert!(history_from(&output(0, "{\"a\":1}\nnot json\n", "")).is_err());
        assert!(history_from(&output(1, "{\"a\":1}\n", "cannot read")).is_err());
    }

    #[test]
    fn the_console_socket_is_one_path_or_the_scripts_refusal() {
        assert_eq!(
            console_path_from(&output(0, "/run/das-recovery-os/A/vnc.sock\n", "")),
            Ok("/run/das-recovery-os/A/vnc.sock".to_string())
        );
        assert_eq!(
            console_path_from(&output(3, "", "no session is running for A\n")),
            Err("no session is running for A".to_string())
        );
        for bad in [
            output(0, "", ""),
            output(0, "/a\n/b\n", ""),
            output(0, "relative\n", ""),
        ] {
            assert!(console_path_from(&bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn last_lines_keeps_the_tail_in_order() {
        let text: String = (1..=15).map(|n| format!("line {n}\n")).collect();
        let got = last_lines(&text, 12);
        assert!(
            got.starts_with("line 4\n") && got.ends_with("line 15"),
            "{got}"
        );
        assert_eq!(last_lines("", 12), "");
    }

    #[test]
    fn a_step_value_that_is_not_a_boolean_reaches_the_library_as_none() {
        use zbus::{OwnedVariant, Variant};
        let mut map = std::collections::HashMap::new();
        map.insert(
            "index".to_string(),
            OwnedVariant::try_from(Variant::from(true)).unwrap(),
        );
        map.insert(
            "email".to_string(),
            OwnedVariant::try_from(Variant::from("yes")).unwrap(),
        );
        let mut got = step_entries(map);
        got.sort();
        assert_eq!(
            got,
            [
                ("email".to_string(), None),
                ("index".to_string(), Some(true))
            ]
        );
    }

    #[test]
    fn an_unknown_or_empty_mode_is_refused_never_read_as_incremental() {
        assert_eq!(parse_mode("full"), Ok(BackupMode::Full));
        assert_eq!(parse_mode("Incremental"), Ok(BackupMode::Incremental));
        for bad in ["", "weekly", "snapshot"] {
            assert!(parse_mode(bad).unwrap_err().contains("mode"), "{bad:?}");
        }
    }

    // --- config writes take the backup singleton (bd DAS-Backup-Manager-lxw)

    #[test]
    fn a_config_write_is_refused_while_a_backup_or_setup_holds_the_singleton() {
        let dir = tempfile::tempdir().unwrap();
        let lock = dir.path().join("das-backup.lock");
        let _backup = buttered_dasd::scrub::FileLock::try_acquire(&lock)
            .unwrap()
            .unwrap();
        let mut ran = false;
        let err = edit_config_at(&lock, || {
            ran = true;
            Ok(())
        })
        .unwrap_err();
        assert!(!ran, "the write ran while the singleton was held");
        assert_eq!(
            err,
            fdo::Error::Failed(btrbk_conf::config_busy_line(&lock)),
            "the GUI shows this message as it is"
        );
    }

    #[test]
    fn a_config_write_runs_and_returns_its_own_result_when_the_singleton_is_free() {
        let dir = tempfile::tempdir().unwrap();
        let lock = dir.path().join("das-backup.lock");
        assert_eq!(edit_config_at(&lock, || Ok(7)), Ok(7));
        let failed = fdo::Error::Failed("Invalid source".into());
        assert_eq!(
            edit_config_at(&lock, || Err::<(), _>(failed.clone())),
            Err(failed)
        );
        let err = edit_config_at(Path::new("/dev/null/das-backup.lock"), || Ok(())).unwrap_err();
        assert!(matches!(err, fdo::Error::Failed(m) if m.contains("/dev/null/das-backup.lock")));
    }

    #[test]
    fn every_method_that_saves_the_config_does_so_under_the_singleton() {
        let src = include_str!("btrdasd-helper.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap()];
        // Built at run time so this test does not count itself.
        let save = format!("{}(&config)", "save_config");
        let save_text = format!("{}(toml_content)", "save_config_text");
        let guarded = format!("{}(|| {{", "edit_config");
        assert_eq!(body.matches(&save).count(), 3, "three writing methods");
        assert_eq!(body.matches(&save_text).count(), 1, "and ConfigSet");
        assert_eq!(body.matches(&guarded).count(), 4);
        // Each save sits inside the edit_config closure that precedes it.
        let saves = body
            .match_indices(&save)
            .chain(body.match_indices(&save_text));
        for (at, _) in saves {
            let opened = body[..at]
                .rfind(&guarded)
                .expect("a save outside edit_config");
            let between = &body[opened..at];
            assert!(
                !between.contains("async fn "),
                "a save outside edit_config: {}",
                &body[at.saturating_sub(200)..at]
            );
        }
    }

    #[test]
    fn config_check_lists_unknown_keys_as_json() {
        let text = "[general]\nversion = \"1\"\ninstall_prefx = \"/usr\"\n";
        assert_eq!(
            config_check_json(text).unwrap(),
            r#"["general.install_prefx is not a key this version reads (did you mean install_prefix?)"]"#
        );
        assert_eq!(
            config_check_json("[general]\nversion = \"1\"\n").unwrap(),
            "[]"
        );
        let err = config_check_json("not [ toml").unwrap_err();
        assert!(matches!(err, fdo::Error::Failed(m) if m.starts_with("Invalid TOML")));
    }

    /// The editor is shown the real file, so what it saves back keeps the
    /// operator's comments and unknown keys (bd DAS-Backup-Manager-28il).
    #[test]
    fn config_get_returns_the_file_as_it_is() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let text = "# operator note\nfuture = 'x' # why\n[general]\nversion = '1'\n";
        std::fs::write(&path, text).unwrap();
        assert_eq!(config_text_at(&path).unwrap(), text);
        let missing = dir.path().join("missing.toml");
        let err = config_text_at(&missing).unwrap_err();
        assert!(matches!(err, fdo::Error::Failed(m) if m.contains("missing.toml")));
        // ConfigGet reads it through here, not through a re-serialisation.
        let src = include_str!("btrdasd-helper.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap()];
        let get = &body[body.find("async fn config_get(").unwrap()..];
        let get = &get[..get.find("async fn config_set(").unwrap()];
        assert!(
            get.contains("config_text_at(Path::new(CANONICAL_CONFIG))"),
            "{get}"
        );
        assert!(!get.contains(".to_toml()"), "{get}");
    }

    #[test]
    fn the_half_selection_methods_are_gone_from_the_interface() {
        let src = include_str!("btrdasd-helper.rs");
        for name in ["backup_snapshot", "backup_send", "backup_boot_archive"] {
            let needle = format!("async fn {name}(");
            // The needle is built at run time so this test does not match itself.
            assert!(
                !src.contains(&needle),
                "{name} is still an interface method"
            );
        }
    }

    /// The refresh must produce a NAMED failure, not nothing. Its result used
    /// to be dropped by `let _ = ..`, which is why a DB the helper could no
    /// longer open showed up as an index that had simply stopped changing.
    #[test]
    fn compute_stats_entry_reports_a_database_it_cannot_open() {
        let err = match compute_stats_entry("/nonexistent-8wx-dir/backup-index.db") {
            Err(e) => e,
            Ok(_) => panic!("a database that cannot be opened must be an error"),
        };
        assert!(
            err.starts_with("open:") || err.starts_with("stat:"),
            "the error must name the step that failed, got: {err}"
        );

        // Positive control: a real database still computes, so the check cannot
        // be passing by failing on everything.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("backup-index.db");
        drop(Database::open(&path).expect("create a real index"));
        let entry = compute_stats_entry(&path.to_string_lossy())
            .expect("a real database must compute an entry");
        assert!(entry.json.contains("\"snapshots\""), "json: {}", entry.json);
        assert!(entry.db_size_bytes > 0, "an opened DB has a nonzero size");
    }

    // --- the jobs that mount wait for the maintenance lock (bd DAS-Backup-Manager-frb)
    //
    // Each runs against a scratch lock and a config with no targets, so
    // nothing is mounted. The restore jobs then stop at their source policy
    // ("no backup targets are configured") — before anything is copied or
    // `btrfs` is run — which is how a test sees that a job got past the lock.

    use buttered_dasd::maintenance::MaintenanceHeld;
    use buttered_dasd::progress::{OrderedProgress, ProgressEvent, ProgressSink};
    use std::sync::mpsc::{self, RecvTimeoutError};
    use std::time::{Duration, Instant};

    /// Long enough to be sure a job is blocked, not merely slow to start.
    const STILL_WAITING: Duration = Duration::from_millis(300);
    /// Ample for a job looking every 10 ms to notice a release or a cancel.
    const NOTICES: Duration = Duration::from_secs(1);

    type Sent = Arc<std::sync::Mutex<Vec<ProgressEvent>>>;

    /// Keeps what the GUI would have been sent.
    struct Gui(Sent);

    impl ProgressSink for Gui {
        fn journal(&mut self, _: LogLevel, _: &str) {}
        fn emit(&mut self, event: ProgressEvent) {
            self.0.lock().unwrap().push(event);
        }
    }

    fn gui_progress() -> (Arc<OrderedProgress>, Sent) {
        let sent: Sent = Arc::default();
        (Arc::new(OrderedProgress::new(Gui(sent.clone()))), sent)
    }

    /// The waiting line, once the GUI has been sent it (within [`NOTICES`]).
    fn waiting_line_sent(sent: &Sent) -> Option<String> {
        let deadline = Instant::now() + NOTICES;
        loop {
            let line = sent.lock().unwrap().iter().find_map(|e| match e {
                ProgressEvent::Log { message, .. }
                    if message.starts_with("Waiting for the DAS maintenance lock") =>
                {
                    Some(message.clone())
                }
                _ => None,
            });
            if line.is_some() || Instant::now() > deadline {
                return line;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// A temp dir holding the lock file, the index, and a snapshot with one
    /// file; a config with no targets that allows restores into the dir.
    struct JobRig {
        dir: tempfile::TempDir,
        config: Config,
    }

    impl JobRig {
        fn new() -> Arc<Self> {
            let dir = tempfile::tempdir().unwrap();
            let mut config = Config::default();
            config.general.db_path = dir.path().join("index.db").to_string_lossy().into_owned();
            config.restore.allowed_roots = vec![dir.path().to_string_lossy().into_owned()];
            std::fs::create_dir(dir.path().join("snap")).unwrap();
            std::fs::write(dir.path().join("snap/hello.txt"), "hi").unwrap();
            Arc::new(Self { dir, config })
        }

        fn path(&self, name: &str) -> std::path::PathBuf {
            self.dir.path().join(name)
        }

        fn site(&self) -> LockSite {
            LockSite {
                path: self.path("das-maintenance.lock"),
                poll: Duration::from_millis(10),
            }
        }

        /// Another job takes the lock and records itself.
        fn hold(&self) -> MaintenanceHeld {
            MaintenanceHeld::try_acquire_at(&self.site().path, "test holder")
                .unwrap()
                .expect("the scratch lock is free")
        }

        fn nothing_done(&self) -> bool {
            !self.path("index.db").exists() && !self.path("restored").exists()
        }
    }

    #[derive(Clone, Copy, Debug)]
    enum Job {
        IndexWalk,
        RestoreFiles,
        RestoreSnapshot,
    }

    /// Run one job on the rig: its summary, either way.
    fn run_job(rig: &JobRig, job: Job, progress: &OrderedProgress) -> Result<String, String> {
        let snap = rig.path("snap").to_string_lossy().into_owned();
        let dest = rig.path("restored").to_string_lossy().into_owned();
        let site = rig.site();
        match job {
            Job::IndexWalk => index_walk_job(&rig.config, "", &site, progress),
            Job::RestoreFiles => restore_files_job(
                &rig.config,
                &snap,
                &dest,
                &["hello.txt".to_string()],
                &site,
                progress,
            )
            .map(|(_, summary)| summary),
            Job::RestoreSnapshot => {
                restore_snapshot_job(&rig.config, &snap, &dest, &site, progress)
                    .map(|(_, summary)| summary)
            }
        }
    }

    /// Whether `out` is what the job does once it is past the lock.
    #[track_caller]
    fn assert_proceeded(job: Job, out: &Result<String, String>) {
        match job {
            Job::IndexWalk => assert_eq!(
                out.as_deref(),
                Ok("Indexed 0 new snapshots (0 discovered, 0 skipped)")
            ),
            Job::RestoreFiles | Job::RestoreSnapshot => assert!(
                matches!(out, Err(e) if e.contains("no backup targets are configured")),
                "{job:?} must reach its source policy, got {out:?}"
            ),
        }
    }

    fn takes_a_free_lock_at_once(job: Job) {
        let rig = JobRig::new();
        let (progress, sent) = gui_progress();
        let started = Instant::now();
        let out = run_job(&rig, job, &progress);
        assert!(started.elapsed() < STILL_WAITING, "{:?}", started.elapsed());
        assert_proceeded(job, &out);
        progress.finish(true, "done");
        assert!(
            !sent
                .lock()
                .unwrap()
                .iter()
                .any(|e| matches!(e, ProgressEvent::Log { message, .. }
                if message.starts_with("Waiting for"))),
            "{job:?} announced a wait with nothing to wait for"
        );
        drop(rig.hold()); // released when done
    }

    fn waits_while_the_lock_is_held_then_proceeds(job: Job) {
        let rig = JobRig::new();
        let holder = rig.hold();
        let (progress, sent) = gui_progress();
        let (tx, rx) = mpsc::channel();
        let (job_rig, job_progress) = (rig.clone(), progress.clone());
        let worker = std::thread::spawn(move || {
            tx.send(run_job(&job_rig, job, &job_progress)).unwrap();
        });

        assert!(
            matches!(
                rx.recv_timeout(STILL_WAITING),
                Err(RecvTimeoutError::Timeout)
            ),
            "{job:?} must wait while another job holds the lock"
        );
        assert!(
            rig.nothing_done(),
            "{job:?} did work before it had the lock"
        );
        let line = waiting_line_sent(&sent).expect("the GUI is told what the job waits for");
        assert!(
            line.contains(&format!("held by test holder pid {}", std::process::id())),
            "{line}"
        );

        drop(holder);
        let out = rx
            .recv_timeout(NOTICES)
            .unwrap_or_else(|_| panic!("{job:?} must proceed once the lock is released"));
        assert_proceeded(job, &out);
        worker.join().unwrap();
    }

    fn stops_waiting_when_cancelled(job: Job) {
        let rig = JobRig::new();
        let holder = rig.hold();
        let (progress, sent) = gui_progress();
        let (tx, rx) = mpsc::channel();
        let (job_rig, job_progress) = (rig.clone(), progress.clone());
        let worker = std::thread::spawn(move || {
            tx.send(run_job(&job_rig, job, &job_progress)).unwrap();
        });
        waiting_line_sent(&sent).expect("the job is waiting");

        progress.cancel();
        let summary = rx
            .recv_timeout(NOTICES)
            .unwrap_or_else(|_| panic!("{job:?}: a cancel must stop the wait"))
            .expect_err("a job cancelled while waiting did nothing");
        worker.join().unwrap();
        assert_eq!(
            summary,
            format!(
                "stopped waiting for the DAS maintenance lock, held by test holder pid {}; \
                 nothing was mounted",
                std::process::id()
            )
        );
        assert!(rig.nothing_done(), "{job:?}");

        // How the D-Bus method ends it: one JobFinished, failed, "cancelled".
        progress.finish(false, &summary);
        match sent.lock().unwrap().last() {
            Some(ProgressEvent::Finished { success, summary }) => {
                assert!(!success);
                assert!(summary.starts_with("cancelled — "), "{summary}");
            }
            other => panic!("{job:?} must end with JobFinished, got {other:?}"),
        }
        drop(holder);
    }

    #[test]
    fn index_walk_takes_a_free_lock_at_once() {
        takes_a_free_lock_at_once(Job::IndexWalk);
    }

    #[test]
    fn index_walk_waits_while_the_lock_is_held_then_proceeds() {
        waits_while_the_lock_is_held_then_proceeds(Job::IndexWalk);
    }

    #[test]
    fn index_walk_stops_waiting_when_cancelled() {
        stops_waiting_when_cancelled(Job::IndexWalk);
    }

    #[test]
    fn restore_files_takes_a_free_lock_at_once() {
        takes_a_free_lock_at_once(Job::RestoreFiles);
    }

    #[test]
    fn restore_files_waits_while_the_lock_is_held_then_proceeds() {
        waits_while_the_lock_is_held_then_proceeds(Job::RestoreFiles);
    }

    #[test]
    fn restore_files_stops_waiting_when_cancelled() {
        stops_waiting_when_cancelled(Job::RestoreFiles);
    }

    #[test]
    fn restore_snapshot_takes_a_free_lock_at_once() {
        takes_a_free_lock_at_once(Job::RestoreSnapshot);
    }

    #[test]
    fn restore_snapshot_waits_while_the_lock_is_held_then_proceeds() {
        waits_while_the_lock_is_held_then_proceeds(Job::RestoreSnapshot);
    }

    #[test]
    fn restore_snapshot_stops_waiting_when_cancelled() {
        stops_waiting_when_cancelled(Job::RestoreSnapshot);
    }

    /// Cancelled with the lock free: the job mounts, then stops at the
    /// boundary before the restore, lets go of the lock, restores nothing
    /// and ends failed, "cancelled after …" (bd DAS-Backup-Manager-yq2).
    fn a_cancelled_restore_stops_before_restoring(job: Job) {
        let rig = JobRig::new();
        let (progress, sent) = gui_progress();
        progress.cancel();
        let out = run_job(&rig, job, &progress);
        assert_eq!(
            out,
            Err("cancelled after mounting the targets; not done: restore".into()),
            "{job:?}"
        );
        assert!(rig.nothing_done(), "{job:?} restored nothing");
        drop(rig.hold()); // the lock was let go
        progress.finish(false, &out.unwrap_err());
        match sent.lock().unwrap().last() {
            Some(ProgressEvent::Finished { success, summary }) => {
                assert!(!success);
                assert_eq!(
                    summary,
                    "cancelled after mounting the targets; not done: restore"
                );
            }
            other => panic!("{job:?} must end with Finished, got {other:?}"),
        }
    }

    // --- the object is served before the name is requested (bd 3i1, 42ic)

    /// A `dbus-daemon` of this test's own, on a socket in a temporary
    /// directory, on which [`HELPER_NAME`] is activatable: a call to the name
    /// is held by the bus and delivered the moment the name is owned, as the
    /// call that activates the installed helper is. The activated program only
    /// sleeps; the test itself claims the name.
    struct PrivateBus {
        daemon: std::process::Child,
        address: String,
        _dir: tempfile::TempDir,
    }

    impl PrivateBus {
        fn start() -> Self {
            use std::io::BufRead;
            let dir = tempfile::tempdir().unwrap();
            let services = dir.path().join("services");
            std::fs::create_dir(&services).unwrap();
            std::fs::write(
                services.join(format!("{HELPER_NAME}.service")),
                format!("[D-BUS Service]\nName={HELPER_NAME}\nExec=/usr/bin/sleep 15\n"),
            )
            .unwrap();
            let config = dir.path().join("bus.conf");
            std::fs::write(
                &config,
                format!(
                    "<busconfig><type>session</type><listen>unix:dir={}</listen>\
                     <servicedir>{}</servicedir><policy context=\"default\">\
                     <allow send_destination=\"*\" eavesdrop=\"true\"/>\
                     <allow eavesdrop=\"true\"/><allow own=\"*\"/></policy></busconfig>",
                    dir.path().display(),
                    services.display()
                ),
            )
            .unwrap();
            let mut daemon = std::process::Command::new("dbus-daemon")
                .arg(format!("--config-file={}", config.display()))
                .args(["--nofork", "--print-address=1"])
                .stdout(std::process::Stdio::piped())
                // It logs each activation there.
                .stderr(std::process::Stdio::null())
                .spawn()
                .expect("this test needs dbus-daemon");
            let mut address = String::new();
            std::io::BufReader::new(daemon.stdout.take().unwrap())
                .read_line(&mut address)
                .unwrap();
            assert!(!address.trim().is_empty(), "dbus-daemon printed no address");
            Self {
                daemon,
                address: address.trim().to_string(),
                _dir: dir,
            }
        }
    }

    impl Drop for PrivateBus {
        fn drop(&mut self) {
            let _ = self.daemon.kill();
            let _ = self.daemon.wait();
        }
    }

    /// Ready again the moment it is polled, so the worker's own queue is
    /// never empty: a task spawned from outside the worker (as the object
    /// server's dispatch task is here) waits until this ends. It says when the
    /// worker has it: spawned after that, the other task cannot be taken from
    /// the outside queue along with it.
    struct KeepWorkerBusy {
        until: std::time::Instant,
        running: Option<std::sync::mpsc::Sender<()>>,
    }

    impl std::future::Future for KeepWorkerBusy {
        type Output = ();
        fn poll(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<()> {
            if let Some(running) = self.running.take() {
                let _ = running.send(());
            }
            if std::time::Instant::now() >= self.until {
                return std::task::Poll::Ready(());
            }
            cx.waker().wake_by_ref();
            std::task::Poll::Pending
        }
    }

    /// Whether the call that activated the name is answered when `claim`
    /// serves the interface and takes the name while the object server's
    /// dispatch task is late to start (held back one second).
    fn activating_call_is_answered<C>(claim: C) -> bool
    where
        C: AsyncFnOnce(&Connection, HelperInterface),
    {
        let bus = PrivateBus::start();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            // Never look at the outside queue while the worker has its own
            // work.
            .global_queue_interval(u32::MAX)
            .enable_all()
            .build()
            .unwrap();
        let conn = runtime
            .block_on(async { Builder::address(bus.address.as_str()).build().await })
            .unwrap();

        // The caller, on a runtime of its own: sent before the name has an
        // owner, so the bus holds it.
        let address = bus.address.clone();
        let caller = std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async {
                    let client = Builder::address(address.as_str()).build().await.unwrap();
                    let call = client.call_method(
                        Some(HELPER_NAME),
                        HELPER_PATH,
                        Some("org.freedesktop.DBus.Introspectable"),
                        "Introspect",
                        &(),
                    );
                    matches!(
                        tokio::time::timeout(std::time::Duration::from_secs(4), call).await,
                        Ok(Ok(_))
                    )
                })
        });
        std::thread::sleep(std::time::Duration::from_millis(300));

        let iface = HelperInterface {
            jobs: Arc::new(Mutex::new(HashMap::new())),
            conn: conn.clone(),
            stats_cache: Arc::new(Mutex::new(HashMap::new())),
            stats_refresh_in_flight: Arc::new(Mutex::new(std::collections::HashSet::new())),
            kept_snapshots: Arc::default(),
            health_reply: Arc::default(),
            session_ends: Arc::default(),
        };
        let (running, is_running) = std::sync::mpsc::channel();
        runtime.spawn(KeepWorkerBusy {
            until: std::time::Instant::now() + std::time::Duration::from_secs(1),
            running: Some(running),
        });
        is_running.recv().unwrap();
        runtime.block_on(claim(&conn, iface));
        caller.join().unwrap()
    }

    #[test]
    fn the_call_that_activated_the_helper_is_answered() {
        assert!(activating_call_is_answered(async |conn, iface| {
            serve_then_claim_name(conn, iface, HELPER_NAME)
                .await
                .unwrap();
        }));
    }

    /// The test above proves something only if this rig loses the call when
    /// the name is taken without waiting for the dispatch task.
    #[test]
    fn a_name_taken_before_dispatch_runs_loses_that_call() {
        assert!(!activating_call_is_answered(async |conn, iface| {
            conn.object_server().at(HELPER_PATH, iface).await.unwrap();
            conn.request_name(HELPER_NAME).await.unwrap();
        }));
    }

    // --- the interface the GUI sees is pinned (bd DAS-Backup-Manager-o3zk)

    /// Serves a `HelperInterface` over a peer-to-peer connection on a socket
    /// pair (no bus, so never the live helper) and returns the lines of the
    /// introspection XML that name the interface's members and their types.
    async fn introspected_members() -> Vec<String> {
        let (server_end, client_end) = std::os::unix::net::UnixStream::pair().unwrap();
        let guid = zbus::Guid::from_static_str("0123456789abcdef0123456789abcdef").unwrap();
        let server = Builder::unix_stream(server_end).server(guid).p2p();
        let client = Builder::unix_stream(client_end).p2p();
        let (server, client) = tokio::try_join!(server.build(), client.build()).unwrap();
        let iface = HelperInterface {
            jobs: Arc::new(Mutex::new(HashMap::new())),
            conn: server.clone(),
            stats_cache: Arc::new(Mutex::new(HashMap::new())),
            stats_refresh_in_flight: Arc::new(Mutex::new(std::collections::HashSet::new())),
            kept_snapshots: Arc::default(),
            health_reply: Arc::default(),
            session_ends: Arc::default(),
        };
        server
            .object_server()
            .at("/org/dasbackup/Helper1", iface)
            .await
            .unwrap();
        // `at` returns before the dispatch task listens; ask until answered.
        let mut xml = None;
        for _ in 0..40 {
            let call = client.call_method(
                None::<&str>,
                "/org/dasbackup/Helper1",
                Some("org.freedesktop.DBus.Introspectable"),
                "Introspect",
                &(),
            );
            if let Ok(Ok(reply)) =
                tokio::time::timeout(std::time::Duration::from_millis(250), call).await
            {
                xml = Some(reply.body().deserialize::<String>().unwrap());
                break;
            }
        }
        let xml = xml.expect("the object server never answered Introspect");
        let start = xml
            .find("<interface name=\"org.dasbackup.Helper1\">")
            .expect("interface org.dasbackup.Helper1 missing");
        let rest = &xml[start..];
        let rest = &rest[..rest.find("</interface>").unwrap()];
        rest.lines()
            .map(str::trim)
            .filter(|l| {
                ["<method", "<signal", "<arg", "<property"]
                    .iter()
                    .any(|p| l.starts_with(p))
            })
            .map(str::to_string)
            .collect()
    }

    #[tokio::test]
    async fn the_interface_names_methods_signals_and_signatures_the_gui_calls() {
        // Recorded from the zbus 5 helper before the move to zbus 6: every
        // signal and method, its argument names and D-Bus types, in order.
        // The GUI (`gui/src/dbusclient.cpp`) depends on exactly these.
        const EXPECTED: &str = r#"<signal name="JobProgress">
<arg name="job_id" type="s"/>
<arg name="stage" type="s"/>
<arg name="percent" type="i"/>
<arg name="message" type="s"/>
<signal name="JobLog">
<arg name="job_id" type="s"/>
<arg name="level" type="s"/>
<arg name="message" type="s"/>
<signal name="JobFinished">
<arg name="job_id" type="s"/>
<arg name="success" type="b"/>
<arg name="summary" type="s"/>
<method name="BackupRun">
<arg name="mode" type="s" direction="in"/>
<arg name="sources" type="as" direction="in"/>
<arg name="targets" type="as" direction="in"/>
<arg name="dry_run" type="b" direction="in"/>
<arg name="steps" type="a{sv}" direction="in"/>
<arg type="s" direction="out"/>
<method name="IndexWalk">
<arg name="target_path" type="s" direction="in"/>
<arg type="s" direction="out"/>
<method name="IndexStats">
<arg type="s" direction="out"/>
<method name="IndexListSnapshots">
<arg type="s" direction="out"/>
<method name="IndexListFiles">
<arg name="snapshot_id" type="x" direction="in"/>
<arg name="limit" type="x" direction="in"/>
<arg name="offset" type="x" direction="in"/>
<arg type="s" direction="out"/>
<method name="IndexSearch">
<arg name="query" type="s" direction="in"/>
<arg name="limit" type="x" direction="in"/>
<arg type="s" direction="out"/>
<method name="IndexBackupHistory">
<arg name="limit" type="x" direction="in"/>
<arg type="s" direction="out"/>
<method name="IndexSnapshotPath">
<arg name="snapshot_id" type="x" direction="in"/>
<arg type="s" direction="out"/>
<method name="RestoreFiles">
<arg name="snapshot" type="s" direction="in"/>
<arg name="dest" type="s" direction="in"/>
<arg name="files" type="as" direction="in"/>
<arg type="s" direction="out"/>
<method name="RestoreSnapshot">
<arg name="snapshot" type="s" direction="in"/>
<arg name="dest" type="s" direction="in"/>
<arg type="s" direction="out"/>
<method name="ConfigGet">
<arg type="s" direction="out"/>
<method name="PanelConfigGet">
<arg type="s" direction="out"/>
<method name="ConfigCheck">
<arg name="toml_content" type="s" direction="in"/>
<arg type="s" direction="out"/>
<method name="ConfigSet">
<arg name="toml_content" type="s" direction="in"/>
<method name="ScheduleGet">
<arg type="s" direction="out"/>
<method name="ScheduleSet">
<arg name="incremental" type="s" direction="in"/>
<arg name="full" type="s" direction="in"/>
<arg name="delay" type="u" direction="in"/>
<method name="ScheduleEnable">
<arg name="enabled" type="b" direction="in"/>
<method name="SubvolAdd">
<arg name="source" type="s" direction="in"/>
<arg name="name" type="s" direction="in"/>
<method name="SubvolRemove">
<arg name="source" type="s" direction="in"/>
<arg name="name" type="s" direction="in"/>
<method name="CoverageList">
<arg type="s" direction="out"/>
<method name="CoverageAccept">
<arg name="volume" type="s" direction="in"/>
<arg name="subvolume" type="s" direction="in"/>
<arg name="target" type="s" direction="in"/>
<arg type="s" direction="out"/>
<method name="RaidAcceptPreview">
<arg name="label" type="s" direction="in"/>
<arg type="s" direction="out"/>
<method name="RaidAccept">
<arg name="label" type="s" direction="in"/>
<arg name="typed" type="s" direction="in"/>
<arg type="s" direction="out"/>
<method name="ScrubPause">
<arg type="s" direction="out"/>
<method name="ScrubResume">
<arg type="s" direction="out"/>
<method name="HealthQuery">
<arg type="s" direction="out"/>
<method name="RecoveryOsStatus">
<arg type="s" direction="out"/>
<method name="RecoveryOsSession">
<arg name="labels" type="as" direction="in"/>
<arg name="unattended" type="b" direction="in"/>
<arg name="mode" type="s" direction="in"/>
<arg name="accept_boot_record_risk" type="b" direction="in"/>
<arg type="s" direction="out"/>
<method name="RecoveryOsSessionEnd">
<arg name="label" type="s" direction="in"/>
<arg type="b" direction="out"/>
<arg type="s" direction="out"/>
<method name="RecoveryOsRecord">
<arg name="label" type="s" direction="in"/>
<arg type="s" direction="out"/>
<method name="RecoveryOsScheduleSet">
<arg name="labels" type="as" direction="in"/>
<arg name="at_epoch" type="x" direction="in"/>
<arg name="mode" type="s" direction="in"/>
<arg type="s" direction="out"/>
<method name="RecoveryOsConsole">
<arg name="label" type="s" direction="in"/>
<arg type="s" direction="out"/>
<method name="JobCancel">
<arg name="job_id" type="s" direction="in"/>
<arg type="b" direction="out"/>"#;
        let members = introspected_members().await;
        assert_eq!(members.join("\n"), EXPECTED);
    }

    #[test]
    fn restore_files_stops_before_restoring_when_cancelled() {
        a_cancelled_restore_stops_before_restoring(Job::RestoreFiles);
    }

    #[test]
    fn restore_snapshot_stops_before_restoring_when_cancelled() {
        a_cancelled_restore_stops_before_restoring(Job::RestoreSnapshot);
    }

    /// Nothing is left to stop in an index walk with no target: the cancel
    /// came too late, and the job ends with its real outcome.
    #[test]
    fn a_cancel_with_nothing_left_to_stop_ends_with_the_real_outcome() {
        let rig = JobRig::new();
        let (progress, sent) = gui_progress();
        progress.cancel();
        let out = run_job(&rig, Job::IndexWalk, &progress);
        assert_proceeded(Job::IndexWalk, &out);
        progress.finish(true, &out.unwrap());
        match sent.lock().unwrap().last() {
            Some(ProgressEvent::Finished { success, summary }) => {
                assert!(success);
                assert!(summary.contains("cancel requested too late"), "{summary}");
            }
            other => panic!("must end with Finished, got {other:?}"),
        }
    }
}
