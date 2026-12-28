//! The recovery-drive panel's rules and its status document (bd 8249 stage 2).
//! Pure: everything the system says comes through [`PanelReads`].
use std::path::Path;

use serde::Serialize;
use serde_json::{Value, json};

use crate::config::{Config, Target, TargetRole};
use crate::holders::safe;
use crate::recovery_os::{
    Assessment, BootVerdict, GuestAgent, HostVersions, RecoveryOs, StoredDrive, StoredState,
    assess, newest_kernel,
};

use super::schedule::schedule_of;
pub use super::schedule::{
    SCHEDULE_MIN_LEAD, UNIT_DIR, UNIT_PREFIX, render_service, render_timer, schedule_state,
    unit_base, validate_schedule,
};

/// Consecutive clean unattended runs, on BOTH drives, before parallel is the
/// everyday choice (decision 7).
pub const CLEAN_RUNS_FOR_PARALLEL: u32 = 3;
/// The first boot-record schema that carries the guest-agent reading.
pub const SCHEMA_FOR_UNATTENDED: u32 = 4;
/// History lines the panel shows per drive.
const HISTORY_SHOWN: usize = 20;

/// What `systemctl show` and the unit file say about one unit. A missing
/// reading is `None`, never 0 or empty.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct UnitFacts {
    pub exists: bool,
    pub active_state: String,
    pub next_elapse_epoch: Option<i64>,
    pub last_trigger_epoch: Option<i64>,
    /// The service's `Result=`.
    pub result: Option<String>,
    pub exec_main_status: Option<i32>,
    pub exec_main_start_epoch: Option<i64>,
    /// When the service's last run ended (`ExecMainExitTimestamp`).
    pub exec_main_exit_epoch: Option<i64>,
    /// Read from the unit file.
    pub on_calendar: Option<String>,
    /// The service's `ExecStart=`, read from the unit file.
    pub exec_start: Option<String>,
    /// The last 5 lines the service's own processes logged since the
    /// schedule's trigger (or, with none, its `OnCalendar=` time); filled in
    /// by the schedule layer through [`PanelReads::journal`], only when the
    /// schedule is neither running nor pending.
    pub last_journal: Vec<String>,
}

/// A scheduled session (filled in by the schedule layer).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Schedule {
    pub unit: String,
    /// The `OnCalendar=` time read back; `None` when it cannot be read.
    pub at_epoch: Option<i64>,
    pub mode: Option<String>,
    /// pending | missed | fired | running
    pub state: String,
    pub detail: String,
}

/// A session holding the drive now (filled in by the schedule layer).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Session {
    /// `job:<id>` | `unit:<name>` | `other:<holder line>`
    pub by: String,
    pub since_epoch: Option<i64>,
    pub domain_state: Option<String>,
    pub attended: Option<bool>,
}

/// What [`status_json`] reads from the system: the helper implements it with
/// the script and systemctl, tests with a scripted one.
pub trait PanelReads {
    /// `recovery-os-vm.sh clean-runs <label>`.
    fn clean_runs(&self, label: &str) -> Result<u32, String>;
    /// `recovery-os-vm.sh history <label>`, newest last.
    fn history(&self, label: &str) -> Result<Vec<Value>, String>;
    fn unit(&self, name: &str) -> Result<UnitFacts, String>;
    /// `virsh domstate recovery-os-updater-<label>`; `None` when virsh cannot say.
    fn domain_state(&self, label: &str) -> Option<String>;
    /// First line of `/run/das-maintenance.lock` if held, else `None`.
    fn lock_holder(&self) -> Option<String>;
    /// The drive's own session holder (`/run/das-recovery-os-vm/<label>.holder`)
    /// when it names a running holder of that disk, in words; `None` when no
    /// record or its holder is gone. A record that cannot be read is an error,
    /// never `None`: a running holder may be what it would have named.
    fn session_holder(&self, label: &str) -> Result<Option<String>, String>;
    /// The id of the helper's running recovery-OS session job, if any.
    fn running_job(&self) -> Option<String>;
    /// The last 5 lines `unit`'s own processes logged since `since_epoch`
    /// (`journalctl -q _SYSTEMD_UNIT=<unit> --since @<since> -n 5 -o cat`):
    /// never systemd's lines about the unit, never an earlier run's. A
    /// journal that cannot be read is an error, never "no lines".
    fn journal(&self, unit: &str, since_epoch: i64) -> Result<Vec<String>, String>;
    /// The unit names (no suffix) of every `das-recovery-os-update-*.timer`
    /// that exists, configured or not; an unreadable directory is an error,
    /// never "none".
    fn schedule_bases(&self) -> Result<Vec<String>, String>;
}

fn agent_words(a: &GuestAgent) -> String {
    match a {
        GuestAgent::Read {
            installed: true,
            enabled,
            ..
        } => {
            if *enabled {
                "installed, enabled".to_string()
            } else {
                "installed, not enabled".to_string()
            }
        }
        GuestAgent::Read { .. } => "not installed".to_string(),
        GuestAgent::Unreadable { reason } => format!("unreadable: {}", safe(reason)),
    }
}

/// Whether `label`'s record admits an unattended session, by the record's own
/// facts: schema 4, a reading (not an error), the guest agent installed and
/// started at boot, verdict not `will`, and the record's mount_uuid equal to
/// the target's. `Err` carries the one sentence the GUI shows.
///
/// This is not the whole of the script's rule: `check_boot_record` also
/// refuses a record older than `MAX_RECORD_AGE_DAYS` (8), one dated in the
/// future, and one made before the drive's last session ended — so right
/// after a session this can say possible and the script still refuse until
/// a backup run records the drive again.
pub fn unattended_possible(
    target: &Target,
    state: &StoredState,
    drive: Option<&StoredDrive>,
) -> Result<(), String> {
    if state.schema_version < SCHEMA_FOR_UNATTENDED {
        return Err(format!(
            "the boot record is schema {}; an unattended session needs schema 4 (let a backup run record the drive again)",
            state.schema_version
        ));
    }
    let Some(target_uuid) = target.mount_uuid.as_deref() else {
        return Err(format!(
            "{} has no mount_uuid in config.toml; the session cannot tie the record to the filesystem",
            target.label
        ));
    };
    let Some(d) = drive else {
        return Err(format!(
            "no record of {} (let a backup run record it)",
            target.label
        ));
    };
    if let Some(e) = &d.error {
        return Err(format!(
            "the last reading of {} failed: {}",
            target.label,
            safe(e)
        ));
    }
    let Some(os) = &d.os else {
        return Err(format!("the record of {} holds no reading", target.label));
    };
    match d.mount_uuid.as_deref() {
        Some(u) if u == target_uuid => {}
        Some(u) => {
            return Err(format!(
                "the record of {} is of filesystem {u}, config mounts {target_uuid}",
                target.label
            ));
        }
        None => {
            return Err(format!(
                "the record of {} names no filesystem; let a backup run record it again",
                target.label
            ));
        }
    }
    if !os.guest_agent.runs_at_boot() {
        return Err(format!(
            "the guest agent does not start at boot in {}'s OS ({}); run an attended session and install/enable qemu-guest-agent",
            target.label,
            agent_words(&os.guest_agent)
        ));
    }
    if os.btrbk_at_boot.verdict == BootVerdict::Will {
        return Err(format!(
            "{}'s OS will run btrbk at boot; an attended session must disable it first",
            target.label
        ));
    }
    Ok(())
}

/// Parallel is the everyday choice once BOTH drives have at least
/// [`CLEAN_RUNS_FOR_PARALLEL`] consecutive clean unattended runs; `None` =
/// count unknown, which is not enough.
pub fn pair_mode_default(clean_runs: &[Option<u32>]) -> &'static str {
    if clean_runs.len() == 2
        && clean_runs
            .iter()
            .all(|c| c.is_some_and(|n| n >= CLEAN_RUNS_FOR_PARALLEL))
    {
        "parallel"
    } else {
        "sequential"
    }
}

/// A session is due when the OS is stale by age; an unknown age is reported
/// stale, not scheduled.
pub fn due(a: &Assessment, max_age_days: u32) -> bool {
    a.age_days.is_some_and(|d| d >= i64::from(max_age_days))
}

/// One drive as the panel shows it.
#[derive(Debug, Clone, PartialEq)]
pub struct DriveStatus {
    pub label: String,
    pub display_name: String,
    pub serials: Vec<String>,
    pub record: Option<Value>,
    pub checked_epoch: Option<i64>,
    pub record_error: Option<String>,
    pub assessment: Option<Assessment>,
    pub due: bool,
    pub verdict: Option<String>,
    pub unattended: Result<(), String>,
    pub clean_runs: Option<u32>,
    pub clean_runs_error: Option<String>,
    pub history: Vec<Value>,
    /// Every history line, newest last; the pair's firing is searched here, not in the display cut.
    pub full_history: Vec<Value>,
    pub history_error: Option<String>,
    pub schedule: Option<Schedule>,
    /// Why this drive's schedule units could not be read.
    pub schedule_error: Option<String>,
    pub session: Option<Session>,
    /// Why a schedule service that could hold this drive could not be read.
    pub session_error: Option<String>,
}

impl DriveStatus {
    /// The GUI's document for this drive; `unattended` is `{possible, why}`.
    pub fn to_json(&self) -> Value {
        json!({
            "label": self.label,
            "display_name": self.display_name,
            "serials": self.serials,
            "checked_epoch": self.checked_epoch,
            "record_error": self.record_error,
            "record": self.record,
            "assessment": self.assessment,
            "due": self.due,
            "verdict": self.verdict,
            "unattended": {
                "possible": self.unattended.is_ok(),
                "why": self.unattended.as_ref().err().cloned().unwrap_or_default(),
            },
            "clean_runs": self.clean_runs,
            "clean_runs_error": self.clean_runs_error,
            "history": self.history,
            "history_error": self.history_error,
            "schedule": self.schedule,
            "schedule_error": self.schedule_error,
            "session": self.session,
            "session_error": self.session_error,
        })
    }
}

fn verdict_word(v: BootVerdict) -> &'static str {
    match v {
        BootVerdict::Will => "will",
        BootVerdict::May => "may",
        BootVerdict::No => "no",
    }
}

/// The trimmed reading the panel shows; a version not read is `null`. A
/// package's `null` is "not installed" only with `packages_read` true; with
/// it false, pacman's database could not be read and the version is unknown.
fn record_value(os: &RecoveryOs, host: &HostVersions) -> Value {
    json!({
        "os": os.os_name,
        "installed": os.installed,
        "last_full_upgrade": os.last_full_upgrade_applied,
        "kernel": newest_kernel(&os.kernels),
        "host_kernel": host.kernel,
        "btrfs_progs": os.packages.get("btrfs-progs"),
        "host_btrfs_progs": host.btrfs_progs,
        "btrbk": os.packages.get("btrbk"),
        "packages_read": os.packages_read,
        "guest_agent": os.guest_agent,
    })
}

/// What every drive's status shares: the clock, the lock's holder, the
/// helper's session job.
struct Now<'a> {
    epoch: i64,
    holder: Option<&'a str>,
    job: Option<&'a str>,
}

fn drive_status(
    cfg: &Config,
    target: &Target,
    state: &Result<Option<StoredState>, String>,
    host: &HostVersions,
    today: &str,
    now: &Now<'_>,
    reads: &dyn PanelReads,
) -> DriveStatus {
    let max_age = cfg.recovery_os.max_age_days;
    let (drive, unattended, mut record_error) = match state {
        Err(e) => (
            None,
            Err(format!("the boot record cannot be read: {e}")),
            Some(e.clone()),
        ),
        Ok(None) => (
            None,
            Err("there is no boot record yet (let a backup run record the drives)".to_string()),
            Some("there is no boot record yet".to_string()),
        ),
        Ok(Some(s)) => {
            let d = s.drives.get(&target.label);
            (d, unattended_possible(target, s, d), None)
        }
    };
    let os = drive.and_then(|d| d.os.as_ref());
    if state.as_ref().is_ok_and(Option::is_some) {
        record_error = match drive {
            None => Some(format!("no record of {}", target.label)),
            Some(d) => match (&d.os, &d.error) {
                (_, Some(e)) => Some(e.clone()),
                // Neither a reading nor an error is no reading: said, never
                // `record: null` beside `record_error: null`.
                (None, None) => Some(format!("the record of {} holds no reading", target.label)),
                (Some(_), None) => None,
            },
        };
    }
    let assessment = os.map(|os| assess(os, host, today, max_age));
    let (clean_runs, clean_runs_error) = match reads.clean_runs(&target.label) {
        Ok(n) => (Some(n), None),
        Err(e) => (None, Some(e)),
    };
    let (full_history, history_error) = match reads.history(&target.label) {
        Ok(h) => (h, None),
        Err(e) => (Vec::new(), Some(e)),
    };
    let skip = full_history.len().saturating_sub(HISTORY_SHOWN);
    let lines: Vec<&Value> = full_history.iter().collect();
    let readable = match &history_error {
        Some(e) => Err(e.as_str()),
        None => Ok(lines.as_slice()),
    };
    let (schedule, schedule_error) = schedule_of(
        &format!("{UNIT_PREFIX}{}", target.label),
        readable,
        now.epoch,
        reads,
    );
    let (session, session_error) = session_of(&target.label, now.holder, now.job, reads);
    DriveStatus {
        label: target.label.clone(),
        display_name: target.display_name.clone(),
        serials: target.effective_serials(),
        record: os.map(|os| record_value(os, host)),
        checked_epoch: drive.map(|d| d.checked_epoch),
        record_error,
        due: assessment.as_ref().is_some_and(|a| due(a, max_age)),
        verdict: os.map(|os| verdict_word(os.btrbk_at_boot.verdict).to_string()),
        assessment,
        unattended,
        clean_runs,
        clean_runs_error,
        history: full_history[skip..].to_vec(),
        full_history,
        history_error,
        schedule,
        schedule_error,
        session,
        session_error,
    }
}

/// The document the GUI renders: every `role = "mirror"` target in config
/// order, each with its record, verdict, reasons, history, schedule and
/// session; and the pair's schedule and session (the `…-both` units).
/// `now_epoch` is the clock schedules are judged by.
pub fn status_json(
    cfg: &Config,
    state: &Result<Option<StoredState>, String>,
    host: &HostVersions,
    today: &str,
    now_epoch: i64,
    reads: &dyn PanelReads,
) -> Value {
    let holder = reads.lock_holder();
    let job = reads.running_job();
    let now = Now {
        epoch: now_epoch,
        holder: holder.as_deref(),
        job: job.as_deref(),
    };
    let drives: Vec<DriveStatus> = cfg
        .targets
        .iter()
        .filter(|t| t.role == TargetRole::Mirror)
        .map(|t| drive_status(cfg, t, state, host, today, &now, reads))
        .collect();
    // The pair's history is both drives' lines (a two-drive run writes one
    // into each); either history unreadable leaves it unknown.
    let pair_lines: Vec<&Value> = drives.iter().flat_map(|d| &d.full_history).collect();
    let pair_history = match drives.iter().find_map(|d| d.history_error.as_deref()) {
        Some(e) => Err(e),
        None => Ok(pair_lines.as_slice()),
    };
    let both = format!("{UNIT_PREFIX}both");
    let (pair_schedule, pair_schedule_error) = schedule_of(&both, pair_history, now_epoch, reads);
    let (pair_session, pair_session_error) = pair_session_of(now.holder, now.job, reads);
    let (orphans, orphans_error) = orphans_of(cfg, now_epoch, reads);
    let mode_default = if drives.len() == 2 {
        pair_mode_default(&[drives[0].clean_runs, drives[1].clean_runs])
    } else {
        "sequential"
    };
    json!({
        "schema": 1,
        "max_age_days": cfg.recovery_os.max_age_days,
        "today": today,
        "pair": {
            "mode_default": mode_default,
            "schedule": pair_schedule,
            "schedule_error": pair_schedule_error,
            "session": pair_session,
            "session_error": pair_session_error,
        },
        "drives": drives.iter().map(DriveStatus::to_json).collect::<Vec<_>>(),
        "orphans": orphans,
        "orphans_error": orphans_error,
    })
}

/// Schedule timers whose label is no longer a configured recovery drive
/// (the pair's `both` unit is not one): such a timer still fires, and only
/// the unit name can clear it (bd DAS-Backup-Manager-epmw). Each is read as
/// any schedule is, with no history (it has no drive to read one from).
fn orphans_of(
    cfg: &Config,
    now_epoch: i64,
    reads: &dyn PanelReads,
) -> (Vec<Value>, Option<String>) {
    let bases = match reads.schedule_bases() {
        Ok(b) => b,
        Err(e) => {
            return (
                Vec::new(),
                Some(format!("the schedule units cannot be listed: {e}")),
            );
        }
    };
    let both = format!("{UNIT_PREFIX}both");
    let orphans = bases
        .iter()
        .filter(|b| **b != both)
        .filter_map(|b| b.strip_prefix(UNIT_PREFIX).map(|l| (b, l)))
        .filter(|(_, l)| {
            !cfg.targets
                .iter()
                .any(|t| t.role == TargetRole::Mirror && t.label == *l)
        })
        .map(|(base, label)| {
            let (schedule, schedule_error) = schedule_of(base, Ok(&[]), now_epoch, reads);
            json!({"label": label, "schedule": schedule, "schedule_error": schedule_error})
        })
        .collect();
    (orphans, None)
}

/// Who holds both drives as a pair: the pair's schedule service when it
/// runs (`unit:<name>`); else a two-drive run's lock line `<a>+<b>` —
/// `job:<id>` when the helper's session job runs, `other:<line>` when not.
/// The pair's service that cannot be read is the error, reported whatever
/// else was found.
fn pair_session_of(
    holder: Option<&str>,
    job: Option<&str>,
    reads: &dyn PanelReads,
) -> (Option<Session>, Option<String>) {
    let both = format!("{UNIT_PREFIX}both");
    let (unit, error) = match running_service(&both, reads) {
        Ok(found) => (found, None),
        Err(e) => (None, Some(e)),
    };
    if let Some((name, facts)) = unit {
        let s = Session {
            by: format!("unit:{name}"),
            since_epoch: facts.exec_main_start_epoch,
            domain_state: None,
            attended: Some(false),
        };
        return (Some(s), with_lock_failure(error, holder));
    }
    let pair = holder.filter(|h| holder_labels(h).len() == 2);
    let s = pair.map(|h| Session {
        by: match job {
            Some(id) => format!("job:{id}"),
            None => format!("other:{h}"),
        },
        since_epoch: None,
        domain_state: None,
        attended: None,
    });
    (s, with_lock_failure(error, holder))
}

/// A schedule service that is running now: `(unit, facts)`; `Ok(None)` when
/// it is not (or does not exist). A unit that cannot be read is an error,
/// never "not running".
fn running_service(
    base: &str,
    reads: &dyn PanelReads,
) -> Result<Option<(String, UnitFacts)>, String> {
    let name = format!("{base}.service");
    let facts = reads
        .unit(&name)
        .map_err(|e| format!("{name} cannot be read: {e}"))?;
    Ok(matches!(facts.active_state.as_str(), "active" | "activating").then_some((name, facts)))
}

/// The reason the maintenance lock could not be examined, when the helper's
/// probe said so (`lock_holder` returns `unknown: <why>` for a lock it
/// cannot check, never `None`): the words for a `session_error`. A holder
/// line, or no holder, is a reading and gives `None`.
fn lock_probe_failure(holder: Option<&str>) -> Option<String> {
    holder.and_then(|h| h.strip_prefix("unknown:")).map(|why| {
        format!(
            "cannot tell whether a session holds the drive: the maintenance lock could not be examined ({})",
            why.trim()
        )
    })
}

/// `error` with the lock probe's failure joined on, both reported.
fn with_lock_failure(error: Option<String>, holder: Option<&str>) -> Option<String> {
    match (error, lock_probe_failure(holder)) {
        (Some(a), Some(b)) => Some(format!("{a}; {b}")),
        (a, b) => a.or(b),
    }
}

/// The drives a maintenance-lock line `recovery-os VM session <label> pid N`
/// names: one, or both of a two-drive run's `<a>+<b>`. Any other line names
/// none.
fn holder_labels(holder: &str) -> Vec<&str> {
    holder
        .strip_prefix("recovery-os VM session ")
        .and_then(|rest| rest.split_whitespace().next())
        .map(|token| token.split('+').filter(|l| !l.is_empty()).collect())
        .unwrap_or_default()
}

/// Who holds `label` now. A schedule service covering it (its own or the
/// pair's) that is active or activating is `unit:<name>` — unless the
/// helper's session job is running and the lock names this drive, when it is
/// `job:<id>` (a timer that fires during a Now session waits on the lock,
/// it does not hold the drive). A lock line `recovery-os VM session <label>
/// …` with neither is `other:<line>`; a two-drive run's line names
/// `<a>+<b>`, and holds both. A job without the lock naming a drive is not
/// attributed to one: the helper does not keep a job's labels. A drive whose
/// own holder runs (`session_holder`) is `other:<holder>` whatever the line
/// names — a kept two-drive run's line names one drive at most (bd qld5).
///
/// The second value says which schedule service could not be read, or that
/// the lock itself could not be examined; it is
/// reported whatever else was found, since an unreadable unit may be the
/// one that holds the drive.
fn session_of(
    label: &str,
    holder: Option<&str>,
    job: Option<&str>,
    reads: &dyn PanelReads,
) -> (Option<Session>, Option<String>) {
    let held_here = holder.is_some_and(|h| holder_labels(h).contains(&label));
    let mut errors = Vec::new();
    let mut unit = None;
    for base in [
        format!("{UNIT_PREFIX}{label}"),
        format!("{UNIT_PREFIX}both"),
    ] {
        match running_service(&base, reads) {
            Ok(Some(found)) if unit.is_none() => unit = Some(found),
            Ok(_) => {}
            Err(e) => errors.push(e),
        }
    }
    // The drive's own holder holds it whatever the lock line names: after a
    // two-drive run's sessions were kept, the line names one drive at most.
    let own = match reads.session_holder(label) {
        Ok(own) => own,
        Err(e) => {
            errors.push(format!("{label}'s session holder cannot be read: {e}"));
            None
        }
    };
    let error = with_lock_failure((!errors.is_empty()).then(|| errors.join("; ")), holder);
    // A job only where the lock names the drive: a kept drive's own holder
    // beside another drive's job is not that job's.
    if held_here && let Some(id) = job {
        let s = Session {
            by: format!("job:{id}"),
            since_epoch: None,
            domain_state: reads.domain_state(label),
            attended: None,
        };
        return (Some(s), error);
    }
    if let Some((name, facts)) = unit {
        let s = Session {
            by: format!("unit:{name}"),
            since_epoch: facts.exec_main_start_epoch,
            domain_state: reads.domain_state(label),
            attended: Some(false),
        };
        return (Some(s), error);
    }
    let other = (held_here || own.is_some()).then(|| Session {
        by: format!("other:{}", own.as_deref().or(holder).unwrap_or_default()),
        since_epoch: None,
        domain_state: reads.domain_state(label),
        attended: None,
    });
    (other, error)
}

/// Where `recovery-os-vm.sh` keeps each drive's session records (its `STATE_DIR`).
pub const RECOVERY_VM_STATE_DIR: &str = "/run/das-recovery-os-vm";

/// A drive's own session holder, from `<state>/<label>.holder` (pid, disk,
/// scope; written whole by the script's `write_record`): its words while that
/// pid runs `btrdasd recovery-os hold-disk --device <disk>`, as the script's
/// `holder_alive` decides. No record, or its holder gone or the pid reused, is
/// `None`; a record that cannot be read or does not parse is an error.
pub fn session_holder_at(
    state: &Path,
    proc_dir: &Path,
    label: &str,
) -> Result<Option<String>, String> {
    let path = state.join(format!("{label}.holder"));
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{} cannot be read: {e}", path.display())),
    };
    let mut lines = text.lines();
    let (pid, disk, scope) = (lines.next(), lines.next(), lines.next());
    let pid = pid
        .filter(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
        .ok_or_else(|| format!("{} names no pid: {:?}", path.display(), text))?;
    let disk = disk
        .filter(|d| !d.is_empty())
        .ok_or_else(|| format!("{} names no disk: {:?}", path.display(), text))?;
    // A gone pid has no cmdline; a zombie's is empty and matches nothing. A
    // cmdline that cannot be read for another reason is not "gone".
    let cmdline = match std::fs::read(proc_dir.join(pid).join("cmdline")) {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("pid {pid}'s command line cannot be read: {e}")),
    };
    let cmdline = String::from_utf8_lossy(&cmdline).replace('\0', " ");
    if !cmdline.contains(&format!(" recovery-os hold-disk --device {disk} ")) {
        return Ok(None);
    }
    Ok(Some(match scope.filter(|s| !s.is_empty()) {
        Some(s) => format!("holder pid {pid} ({s})"),
        None => format!("holder pid {pid}"),
    }))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::config::Retention;
    use std::collections::HashMap;

    pub(crate) const UUID_A: &str = "5eed0008-0000-4000-8000-000000000008";

    pub(crate) fn uuid_a() -> String {
        UUID_A.to_string()
    }

    pub(crate) fn mirror_target(label: &str, uuid: Option<&str>) -> Target {
        Target {
            label: label.to_string(),
            serial: String::new(),
            serials: vec![format!("SER-{label}")],
            mount_uuid: uuid.map(str::to_string),
            mount: format!("/mnt/{label}"),
            role: TargetRole::Mirror,
            retention: Retention::default(),
            display_name: format!("Drive {label}"),
            esp_partuuid: None,
        }
    }

    pub(crate) fn agent_at_boot() -> GuestAgent {
        GuestAgent::Read {
            installed: true,
            enabled: true,
            why: "started by udev".into(),
        }
    }

    pub(crate) fn agent_not_installed() -> GuestAgent {
        GuestAgent::Read {
            installed: false,
            enabled: false,
            why: "package absent".into(),
        }
    }

    pub(crate) fn stored_drive(
        agent: GuestAgent,
        verdict: BootVerdict,
        uuid: Option<String>,
    ) -> StoredDrive {
        let mut os = RecoveryOs {
            guest_agent: agent,
            kernels: vec!["6.17.1-1-cachyos".into()],
            log_read: true,
            installed: Some("2026-01-01".into()),
            last_full_upgrade_applied: Some("2026-09-20".into()),
            ..Default::default()
        };
        os.btrbk_at_boot.verdict = verdict;
        StoredDrive {
            checked_epoch: 1_791_448_102,
            mount_uuid: uuid,
            os: Some(os),
            error: None,
        }
    }

    pub(crate) fn state_v(schema: u32, drives: &[(&str, StoredDrive)]) -> StoredState {
        StoredState {
            schema_version: schema,
            drives: drives
                .iter()
                .map(|(l, d)| (l.to_string(), d.clone()))
                .collect(),
        }
    }

    pub(crate) fn two_mirrors_and_a_primary() -> Config {
        let mut cfg = Config::default();
        let mut primary = mirror_target("primary-22tb", None);
        primary.role = TargetRole::Primary;
        cfg.targets = vec![
            primary,
            mirror_target("system-recovery-A-2tb", Some(UUID_A)),
            mirror_target(
                "system-recovery-B-2tb",
                Some("5eed0010-0000-4000-8000-000000000010"),
            ),
        ];
        cfg
    }

    pub(crate) fn host() -> HostVersions {
        HostVersions {
            kernel: Some("6.17.2-1-cachyos".into()),
            btrfs_progs: Some("6.17-1".into()),
        }
    }

    #[derive(Default)]
    pub(crate) struct Scripted {
        pub(crate) clean: HashMap<&'static str, Result<u32, String>>,
        pub(crate) history: HashMap<&'static str, Result<Vec<Value>, String>>,
        /// Unit name -> facts; a unit not listed does not exist.
        pub(crate) units: HashMap<String, Result<UnitFacts, String>>,
        pub(crate) lock: Option<String>,
        /// Label -> its own session holder; a label not listed has none.
        pub(crate) holders: HashMap<&'static str, Result<Option<String>, String>>,
        pub(crate) domain: Option<String>,
        pub(crate) job: Option<String>,
        /// Unit name -> its journal lines; a unit not listed logged nothing.
        pub(crate) journals: HashMap<String, Result<Vec<String>, String>>,
        /// Each journal read asked for: (unit, since).
        pub(crate) journal_reads: std::sync::Mutex<Vec<(String, i64)>>,
        /// The schedule bases that exist; unset, none.
        pub(crate) bases: Option<Result<Vec<String>, String>>,
    }

    impl PanelReads for Scripted {
        fn clean_runs(&self, label: &str) -> Result<u32, String> {
            self.clean
                .get(label)
                .cloned()
                .unwrap_or_else(|| Err("not scripted".into()))
        }
        fn history(&self, label: &str) -> Result<Vec<Value>, String> {
            self.history
                .get(label)
                .cloned()
                .unwrap_or_else(|| Ok(Vec::new()))
        }
        fn unit(&self, name: &str) -> Result<UnitFacts, String> {
            self.units
                .get(name)
                .cloned()
                .unwrap_or_else(|| Ok(UnitFacts::default()))
        }
        fn domain_state(&self, _label: &str) -> Option<String> {
            self.domain.clone()
        }
        fn lock_holder(&self) -> Option<String> {
            self.lock.clone()
        }
        fn session_holder(&self, label: &str) -> Result<Option<String>, String> {
            self.holders.get(label).cloned().unwrap_or(Ok(None))
        }
        fn running_job(&self) -> Option<String> {
            self.job.clone()
        }
        fn schedule_bases(&self) -> Result<Vec<String>, String> {
            self.bases.clone().unwrap_or_else(|| Ok(Vec::new()))
        }
        fn journal(&self, unit: &str, since_epoch: i64) -> Result<Vec<String>, String> {
            self.journal_reads
                .lock()
                .unwrap()
                .push((unit.to_string(), since_epoch));
            self.journals
                .get(unit)
                .cloned()
                .unwrap_or_else(|| Ok(Vec::new()))
        }
    }

    #[test]
    fn unattended_needs_schema_4_a_reading_the_agent_at_boot_not_will_and_the_same_filesystem() {
        let target = mirror_target("system-recovery-A-2tb", Some(UUID_A));
        let good = stored_drive(agent_at_boot(), BootVerdict::May, Some(uuid_a()));
        let state = state_v(4, &[("system-recovery-A-2tb", good.clone())]);
        assert_eq!(
            unattended_possible(&target, &state, state.drives.get(&target.label)),
            Ok(())
        );

        let v3 = state_v(3, &[("system-recovery-A-2tb", good.clone())]);
        assert!(
            unattended_possible(&target, &v3, v3.drives.get(&target.label))
                .unwrap_err()
                .contains("schema 4")
        );
        assert!(
            unattended_possible(&target, &state, None)
                .unwrap_err()
                .contains("no record")
        );

        let mut err = good.clone();
        err.os = None;
        err.error = Some("could not read".into());
        assert!(
            unattended_possible(&target, &state, Some(&err))
                .unwrap_err()
                .contains("could not read")
        );

        let no_agent = stored_drive(
            agent_not_installed(),
            BootVerdict::May,
            good.mount_uuid.clone(),
        );
        assert!(
            unattended_possible(&target, &state, Some(&no_agent))
                .unwrap_err()
                .contains("guest agent")
        );

        let will = stored_drive(agent_at_boot(), BootVerdict::Will, good.mount_uuid.clone());
        assert!(
            unattended_possible(&target, &state, Some(&will))
                .unwrap_err()
                .contains("will run btrbk")
        );

        let other_fs = stored_drive(
            agent_at_boot(),
            BootVerdict::May,
            Some("5eed0010-0000-4000-8000-000000000010".into()),
        );
        assert!(
            unattended_possible(&target, &state, Some(&other_fs))
                .unwrap_err()
                .contains("filesystem")
        );
        let no_uuid = stored_drive(agent_at_boot(), BootVerdict::May, None);
        assert!(
            unattended_possible(&target, &state, Some(&no_uuid))
                .unwrap_err()
                .contains("filesystem")
        );
        let target_no_uuid = mirror_target("system-recovery-A-2tb", None);
        assert!(
            unattended_possible(&target_no_uuid, &state, Some(&good))
                .unwrap_err()
                .contains("mount_uuid")
        );
    }

    #[test]
    fn parallel_is_the_default_only_once_both_drives_have_three_clean_runs() {
        assert_eq!(pair_mode_default(&[Some(3), Some(3)]), "parallel");
        assert_eq!(pair_mode_default(&[Some(7), Some(3)]), "parallel");
        assert_eq!(pair_mode_default(&[Some(3), Some(2)]), "sequential");
        assert_eq!(pair_mode_default(&[None, Some(9)]), "sequential");
        assert_eq!(pair_mode_default(&[]), "sequential");
        assert_eq!(pair_mode_default(&[Some(3)]), "sequential");
    }

    #[test]
    fn due_is_stale_by_age_not_by_any_other_reason() {
        let by_age = Assessment {
            age_days: Some(61),
            stale: true,
            reasons: vec!["last applied full upgrade 61 days ago".into()],
            ..Default::default()
        };
        assert!(due(&by_age, 60));
        let by_kernel = Assessment {
            age_days: Some(3),
            stale: true,
            reasons: vec!["kernel series behind".into()],
            ..Default::default()
        };
        assert!(!due(&by_kernel, 60));
        let unknown = Assessment {
            age_days: None,
            stale: true,
            ..Default::default()
        };
        assert!(
            !due(&unknown, 60),
            "an unknown age is not 'due' (it is reported stale, not scheduled)"
        );
        assert!(due(
            &Assessment {
                age_days: Some(60),
                stale: true,
                ..Default::default()
            },
            60
        ));
    }

    #[test]
    fn status_json_has_every_key_the_gui_reads_and_only_mirror_targets() {
        let cfg = two_mirrors_and_a_primary();
        let state = Ok(Some(state_v(
            4,
            &[(
                "system-recovery-A-2tb",
                stored_drive(agent_at_boot(), BootVerdict::May, Some(uuid_a())),
            )],
        )));
        let reads = Scripted {
            clean: [
                ("system-recovery-A-2tb", Ok(2)),
                (
                    "system-recovery-B-2tb",
                    Err("history cannot be read".into()),
                ),
            ]
            .into(),
            history: [(
                "system-recovery-A-2tb",
                Ok(vec![
                    json!({"label":"system-recovery-A-2tb","outcome":"clean"}),
                ]),
            )]
            .into(),
            ..Default::default()
        };
        let j = status_json(&cfg, &state, &host(), "2026-10-08", 1_791_500_000, &reads);
        assert_eq!(j["schema"], 1);
        assert_eq!(j["max_age_days"], 60);
        assert_eq!(j["today"], "2026-10-08");
        assert!(
            j["drives"][0]["session_error"].is_null(),
            "a reading, not an error"
        );
        for key in [
            "mode_default",
            "schedule",
            "schedule_error",
            "session",
            "session_error",
        ] {
            assert!(j["pair"].get(key).is_some(), "pair missing {key}");
        }
        assert_eq!(
            j["drives"].as_array().unwrap().len(),
            2,
            "primary-22tb is not a drive here"
        );
        let a = &j["drives"][0];
        for key in [
            "label",
            "display_name",
            "serials",
            "checked_epoch",
            "record_error",
            "record",
            "assessment",
            "due",
            "verdict",
            "unattended",
            "clean_runs",
            "clean_runs_error",
            "history",
            "history_error",
            "schedule",
            "schedule_error",
            "session",
            "session_error",
        ] {
            assert!(a.get(key).is_some(), "missing {key}: {a}");
        }
        for key in [
            "os",
            "installed",
            "last_full_upgrade",
            "kernel",
            "host_kernel",
            "btrfs_progs",
            "host_btrfs_progs",
            "btrbk",
            "packages_read",
            "guest_agent",
        ] {
            assert!(a["record"].get(key).is_some(), "record missing {key}");
        }
        assert_eq!(a["record"]["kernel"], "6.17.1-1-cachyos");
        assert_eq!(a["verdict"], "may");
        assert_eq!(a["unattended"]["possible"], true);
        assert_eq!(a["unattended"]["why"], "");
        assert_eq!(a["clean_runs"], 2);
        assert!(a["clean_runs_error"].is_null());
        assert_eq!(a["history"].as_array().unwrap().len(), 1);
        assert!(a["history_error"].is_null());
        let b = &j["drives"][1];
        assert!(
            b["record"].is_null() && b["checked_epoch"].is_null(),
            "B has no reading"
        );
        assert!(b["verdict"].is_null() && b["assessment"].is_null());
        assert_eq!(b["unattended"]["possible"], false);
        assert!(!b["unattended"]["why"].as_str().unwrap().is_empty());
        assert!(
            b["clean_runs"].is_null(),
            "a refused count is null, never 0"
        );
        assert_eq!(b["clean_runs_error"], "history cannot be read");
        assert!(b["record_error"].as_str().unwrap().contains("no record"));
        assert_eq!(j["pair"]["mode_default"], "sequential");
    }

    #[test]
    fn status_json_with_an_unreadable_state_file_says_so_on_every_drive() {
        let cfg = two_mirrors_and_a_primary();
        let state: Result<Option<StoredState>, String> =
            Err("/var/lib/das-backup/recovery-os.json: corrupt".into());
        let j = status_json(
            &cfg,
            &state,
            &host(),
            "2026-10-08",
            1_791_500_000,
            &Scripted::default(),
        );
        for d in j["drives"].as_array().unwrap() {
            assert!(d["record_error"].as_str().unwrap().contains("corrupt"));
            assert_eq!(d["unattended"]["possible"], false);
        }
    }

    #[test]
    fn history_shows_only_the_last_twenty_and_parallel_needs_both_counts() {
        let cfg = two_mirrors_and_a_primary();
        let lines: Vec<Value> = (0..25).map(|i| json!({"n": i})).collect();
        let reads = Scripted {
            clean: [
                ("system-recovery-A-2tb", Ok(3)),
                ("system-recovery-B-2tb", Ok(3)),
            ]
            .into(),
            history: [("system-recovery-A-2tb", Ok(lines))].into(),
            ..Default::default()
        };
        let j = status_json(
            &cfg,
            &Ok(None),
            &host(),
            "2026-10-08",
            1_791_500_000,
            &reads,
        );
        let h = j["drives"][0]["history"].as_array().unwrap();
        assert_eq!(h.len(), 20);
        assert_eq!(h[0]["n"], 5);
        assert_eq!(h[19]["n"], 24, "newest last");
        assert_eq!(j["pair"]["mode_default"], "parallel");
    }

    #[test]
    fn an_unreadable_history_is_an_error_not_an_empty_list() {
        let cfg = two_mirrors_and_a_primary();
        let reads = Scripted {
            history: [("system-recovery-A-2tb", Err("history is corrupt".into()))].into(),
            ..Default::default()
        };
        let j = status_json(
            &cfg,
            &Ok(None),
            &host(),
            "2026-10-08",
            1_791_500_000,
            &reads,
        );
        let a = &j["drives"][0];
        assert_eq!(a["history_error"], "history is corrupt");
        assert!(a["history"].as_array().unwrap().is_empty());
        // B has no scripted error: an empty history is a reading, no error.
        assert!(j["drives"][1]["history_error"].is_null());
    }

    /// A `das-recovery-os-update-<label>` timer whose target left the
    /// configuration still fires; the status lists it as an orphan so the
    /// panel can show and clear it (bd epmw). The pair's `both` unit and the
    /// configured drives' own units are not orphans.
    #[test]
    fn a_schedule_unit_of_a_label_no_longer_in_config_is_listed_as_an_orphan() {
        let cfg = two_mirrors_and_a_primary();
        let gone = format!("{UNIT_PREFIX}gone-3tb");
        let mut units = HashMap::new();
        units.insert(
            format!("{gone}.timer"),
            Ok(UnitFacts {
                exists: true,
                active_state: "active".into(),
                next_elapse_epoch: Some(1_791_600_000),
                ..Default::default()
            }),
        );
        units.insert(
            format!("{gone}.service"),
            Ok(UnitFacts {
                exists: true,
                active_state: "inactive".into(),
                ..Default::default()
            }),
        );
        let reads = Scripted {
            units,
            bases: Some(Ok(vec![
                format!("{UNIT_PREFIX}system-recovery-A-2tb"),
                format!("{UNIT_PREFIX}both"),
                gone.clone(),
            ])),
            ..Default::default()
        };
        let j = status_json(
            &cfg,
            &Ok(None),
            &host(),
            "2026-10-08",
            1_791_500_000,
            &reads,
        );
        let orphans = j["orphans"].as_array().unwrap();
        assert_eq!(orphans.len(), 1, "{orphans:?}");
        assert_eq!(orphans[0]["label"], "gone-3tb");
        assert_eq!(orphans[0]["schedule"]["unit"], format!("{gone}.timer"));
        assert_eq!(orphans[0]["schedule"]["state"], "pending");
        assert!(orphans[0]["schedule_error"].is_null());
        assert!(j["orphans_error"].is_null());
    }

    #[test]
    fn no_orphans_is_an_empty_list_and_an_unreadable_listing_is_an_error_not_none() {
        let cfg = two_mirrors_and_a_primary();
        let none = Scripted::default();
        let j = status_json(&cfg, &Ok(None), &host(), "2026-10-08", 1_791_500_000, &none);
        assert!(j["orphans"].as_array().unwrap().is_empty());
        assert!(j["orphans_error"].is_null());
        let bad = Scripted {
            bases: Some(Err("Cannot list /etc/systemd/system: denied".into())),
            ..Default::default()
        };
        let j = status_json(&cfg, &Ok(None), &host(), "2026-10-08", 1_791_500_000, &bad);
        assert!(j["orphans"].as_array().unwrap().is_empty());
        assert!(j["orphans_error"].as_str().unwrap().contains("denied"));
    }

    #[test]
    fn a_fired_schedule_with_an_unreadable_history_says_the_outcome_is_unknown() {
        let cfg = two_mirrors_and_a_primary();
        let fired = || {
            Ok(UnitFacts {
                exists: true,
                active_state: "active".into(),
                last_trigger_epoch: Some(1_791_490_000),
                ..Default::default()
            })
        };
        let idle = || {
            Ok(UnitFacts {
                exists: true,
                active_state: "inactive".into(),
                exec_main_status: Some(1),
                exec_main_start_epoch: Some(1_791_490_001),
                ..Default::default()
            })
        };
        let a_base = format!("{UNIT_PREFIX}system-recovery-A-2tb");
        let both = format!("{UNIT_PREFIX}both");
        let mut units = HashMap::new();
        for base in [&a_base, &both] {
            units.insert(format!("{base}.timer"), fired());
            units.insert(format!("{base}.service"), idle());
        }
        let reads = Scripted {
            history: [("system-recovery-A-2tb", Err("history is corrupt".into()))].into(),
            units,
            ..Default::default()
        };
        let j = status_json(
            &cfg,
            &Ok(None),
            &host(),
            "2026-10-08",
            1_791_500_000,
            &reads,
        );
        for detail in [
            &j["drives"][0]["schedule"]["detail"],
            &j["pair"]["schedule"]["detail"],
        ] {
            let d = detail.as_str().unwrap();
            assert!(
                d.starts_with("outcome unknown: the history cannot be read (history is corrupt)"),
                "never refused: {d}"
            );
        }
    }

    #[test]
    fn due_reaches_the_document_only_for_a_drive_stale_by_age() {
        let cfg = two_mirrors_and_a_primary();
        let state = Ok(Some(state_v(
            4,
            &[(
                "system-recovery-A-2tb",
                stored_drive(agent_at_boot(), BootVerdict::May, Some(uuid_a())),
            )],
        )));
        // Last full upgrade 2026-09-20: 18 days old on 2026-10-08, 103 on 2027-01-01.
        let fresh = status_json(
            &cfg,
            &state,
            &host(),
            "2026-10-08",
            1_791_500_000,
            &Scripted::default(),
        );
        assert_eq!(fresh["max_age_days"], 60);
        assert_eq!(fresh["drives"][0]["due"], false);
        let old = status_json(
            &cfg,
            &state,
            &host(),
            "2027-01-01",
            1_791_500_000,
            &Scripted::default(),
        );
        assert_eq!(old["max_age_days"], cfg.recovery_os.max_age_days);
        assert!(old["drives"][0]["assessment"]["age_days"].as_i64().unwrap() >= 60);
        assert_eq!(old["drives"][0]["due"], true);
        // B has no reading: nothing to be due.
        assert_eq!(old["drives"][1]["due"], false);
    }

    // --- schedules (Task 6)

    #[test]
    fn a_record_with_neither_reading_nor_error_says_so_in_record_error() {
        let cfg = two_mirrors_and_a_primary();
        let empty = StoredDrive {
            checked_epoch: 1_791_448_102,
            mount_uuid: None,
            os: None,
            error: None,
        };
        let state = state_v(4, &[("system-recovery-A-2tb", empty)]);
        let j = status_json(
            &cfg,
            &Ok(Some(state)),
            &host(),
            "2026-10-08",
            1_791_500_000,
            &Scripted::default(),
        );
        let a = &j["drives"][0];
        assert!(a["record"].is_null());
        assert_eq!(
            a["record_error"],
            "the record of system-recovery-A-2tb holds no reading"
        );
        assert_eq!(a["unattended"]["why"], a["record_error"]);
    }

    #[test]
    fn a_package_version_not_read_is_told_apart_from_one_not_installed() {
        let os = |read: bool| -> RecoveryOs {
            serde_json::from_str(&format!(
                r#"{{"os_name":"Arch Linux","last_full_upgrade_applied":null,"last_full_upgrade_attempted":null,"last_attempt_completed":false,"log_read":true,"modules_read":true,"kernels":[],"packages":{{}},"packages_read":{read},"problems":[]}}"#
            ))
            .unwrap()
        };
        // Both versions are null; only packages_read says which null it is.
        let absent = record_value(&os(true), &host());
        assert!(absent["btrbk"].is_null() && absent["btrfs_progs"].is_null());
        assert_eq!(absent["packages_read"], true, "{absent}");
        let unread = record_value(&os(false), &host());
        assert!(unread["btrbk"].is_null() && unread["btrfs_progs"].is_null());
        assert_eq!(unread["packages_read"], false, "{unread}");
    }

    #[test]
    fn a_later_session_never_hides_the_line_a_fired_schedule_wrote() {
        // The schedule's own line is not the newest once a Now session ran
        // after it: the whole history is searched, never only its last line.
        let cfg = two_mirrors_and_a_primary();
        let a_base = format!("{UNIT_PREFIX}system-recovery-A-2tb");
        let at = "2026-10-08 03:00:00";
        let at_epoch = crate::caldate::local_epoch(at).unwrap();
        let own = serde_json::json!({"start": at_epoch + 30, "outcome": "kept", "exit": 3, "unattended": true});
        let later_now = serde_json::json!({"start": at_epoch + 20_000, "outcome": "clean", "exit": 0, "unattended": false});
        let with_trigger = |trigger: Option<i64>| {
            let mut units = HashMap::new();
            units.insert(
                format!("{a_base}.timer"),
                Ok(UnitFacts {
                    exists: true,
                    active_state: "active".into(),
                    last_trigger_epoch: trigger,
                    on_calendar: Some(at.into()),
                    ..Default::default()
                }),
            );
            units.insert(
                format!("{a_base}.service"),
                Ok(UnitFacts {
                    exists: true,
                    active_state: "inactive".into(),
                    exec_main_status: Some(3),
                    exec_main_start_epoch: trigger.map(|t| t + 1),
                    exec_main_exit_epoch: trigger.map(|t| t + 600),
                    ..Default::default()
                }),
            );
            let reads = Scripted {
                history: [(
                    "system-recovery-A-2tb",
                    Ok(vec![own.clone(), later_now.clone()]),
                )]
                .into(),
                units,
                ..Default::default()
            };
            status_json(
                &cfg,
                &Ok(None),
                &host(),
                "2026-10-08",
                at_epoch + 30_000,
                &reads,
            )
        };
        // The trigger is known: the line inside the service's run.
        let j = with_trigger(Some(at_epoch));
        assert_eq!(j["drives"][0]["schedule"]["detail"], "kept (exit 3)");
        // The host restarted since (no trigger): the unattended line inside
        // the start window.
        let j = with_trigger(None);
        assert_eq!(j["drives"][0]["schedule"]["state"], "fired");
        assert_eq!(
            j["drives"][0]["schedule"]["detail"],
            "ran before the host restarted: kept (exit 3)"
        );
    }

    #[test]
    fn the_guest_agent_is_put_in_the_exact_words_the_gui_shows() {
        assert_eq!(agent_words(&agent_at_boot()), "installed, enabled");
        assert_eq!(
            agent_words(&GuestAgent::Read {
                installed: true,
                enabled: false,
                why: "x".into()
            }),
            "installed, not enabled"
        );
        assert_eq!(agent_words(&agent_not_installed()), "not installed");
        assert_eq!(
            agent_words(&GuestAgent::Unreadable {
                reason: "no log".into()
            }),
            "unreadable: no log"
        );
        // And the sentence a refusal carries.
        let target = mirror_target("system-recovery-A-2tb", Some(UUID_A));
        let no_agent = stored_drive(agent_not_installed(), BootVerdict::May, Some(uuid_a()));
        let state = state_v(4, &[("system-recovery-A-2tb", no_agent.clone())]);
        assert!(
            unattended_possible(&target, &state, Some(&no_agent))
                .unwrap_err()
                .contains("in system-recovery-A-2tb's OS (not installed);")
        );
    }

    #[test]
    fn the_first_running_schedule_service_is_the_one_named() {
        let a = "system-recovery-A-2tb";
        let own = format!("{UNIT_PREFIX}{a}.service");
        let pair = format!("{UNIT_PREFIX}both.service");
        let running = |state: &str| {
            Ok(UnitFacts {
                exists: true,
                active_state: state.into(),
                exec_main_start_epoch: Some(1_791_499_000),
                ..Default::default()
            })
        };
        let mut reads = Scripted::default();
        reads.units.insert(own.clone(), running("active"));
        reads.units.insert(pair.clone(), running("activating"));
        let (s, err) = session_of(a, None, None, &reads);
        assert_eq!(err, None);
        assert_eq!(s.unwrap().by, format!("unit:{own}"));
        // Only the pair's running: that one.
        let mut reads = Scripted::default();
        reads.units.insert(pair.clone(), running("active"));
        let (s, _) = session_of(a, None, None, &reads);
        assert_eq!(s.unwrap().by, format!("unit:{pair}"));
    }

    #[test]
    fn status_fills_schedules_and_sessions_from_units_jobs_and_the_lock() {
        let cfg = two_mirrors_and_a_primary();
        let a_base = format!("{UNIT_PREFIX}system-recovery-A-2tb");
        let both = format!("{UNIT_PREFIX}both");
        let mut units = HashMap::new();
        units.insert(
            format!("{a_base}.timer"),
            Ok(UnitFacts {
                exists: true,
                active_state: "active".into(),
                next_elapse_epoch: Some(1_791_600_000),
                on_calendar: Some("2026-10-09 22:00:00".into()),
                ..Default::default()
            }),
        );
        units.insert(
            format!("{both}.timer"),
            Err("systemctl cannot be asked".to_string()),
        );
        let reads = Scripted {
            units,
            lock: Some("recovery-os VM session system-recovery-B-2tb pid 4242".into()),
            domain: Some("running".into()),
            ..Default::default()
        };
        let j = status_json(
            &cfg,
            &Ok(None),
            &host(),
            "2026-10-08",
            1_791_500_000,
            &reads,
        );
        let a = &j["drives"][0];
        assert_eq!(a["schedule"]["state"], "pending", "{a}");
        assert_eq!(a["schedule"]["unit"], format!("{a_base}.timer"));
        assert!(a["schedule_error"].is_null());
        assert!(a["session"].is_null(), "the lock names B, not A");
        let b = &j["drives"][1];
        assert!(
            b["schedule"].is_null() && b["schedule_error"].is_null(),
            "B has no unit: no schedule, and that is a reading"
        );
        assert_eq!(
            b["session"]["by"],
            "other:recovery-os VM session system-recovery-B-2tb pid 4242"
        );
        assert!(b["session"]["since_epoch"].is_null() && b["session"]["attended"].is_null());
        assert_eq!(b["session"]["domain_state"], "running");
        assert!(j["pair"]["schedule"].is_null());
        assert!(
            j["pair"]["schedule_error"]
                .as_str()
                .unwrap()
                .contains("cannot be asked"),
            "an unreadable unit is an error, never 'no schedule'"
        );

        let job = Scripted {
            job: Some("job-7".into()),
            lock: Some("recovery-os VM session system-recovery-B-2tb pid 4242".into()),
            ..Default::default()
        };
        let j = status_json(&cfg, &Ok(None), &host(), "2026-10-08", 1_791_500_000, &job);
        assert_eq!(j["drives"][1]["session"]["by"], "job:job-7");

        let mut units = HashMap::new();
        units.insert(
            format!("{both}.service"),
            Ok(UnitFacts {
                exists: true,
                active_state: "activating".into(),
                exec_main_start_epoch: Some(1_791_499_000),
                ..Default::default()
            }),
        );
        let unit = Scripted {
            units,
            ..Default::default()
        };
        let j = status_json(&cfg, &Ok(None), &host(), "2026-10-08", 1_791_500_000, &unit);
        for d in j["drives"].as_array().unwrap() {
            assert_eq!(d["session"]["by"], format!("unit:{both}.service"));
            assert_eq!(d["session"]["since_epoch"], 1_791_499_000);
            assert_eq!(d["session"]["attended"], false);
        }
        assert_eq!(j["pair"]["session"]["by"], format!("unit:{both}.service"));
    }

    pub(crate) fn fired_pair_units(
        trigger: i64,
        start: i64,
        exit: i64,
    ) -> HashMap<String, Result<UnitFacts, String>> {
        let both = format!("{UNIT_PREFIX}both");
        let mut units = HashMap::new();
        units.insert(
            format!("{both}.timer"),
            Ok(UnitFacts {
                exists: true,
                active_state: "active".into(),
                last_trigger_epoch: Some(trigger),
                on_calendar: Some("2026-10-09 03:00:00".into()),
                ..Default::default()
            }),
        );
        units.insert(
            format!("{both}.service"),
            Ok(UnitFacts {
                exists: true,
                active_state: "inactive".into(),
                exec_main_start_epoch: Some(start),
                exec_main_exit_epoch: Some(exit),
                exec_main_status: Some(0),
                result: Some("success".into()),
                exec_start: Some(
                    "/x.sh session a b --mode sequential --unattended --wait-lock 180".into(),
                ),
                ..Default::default()
            }),
        );
        units
    }

    #[test]
    fn a_pair_firing_older_than_the_display_cut_is_still_found() {
        // 25 later lines per drive push the pair's firing out of the 20-line
        // display cut; the pair must still read its outcome (bd 6obo 1).
        let cfg = two_mirrors_and_a_primary();
        let trigger = 1_791_000_000;
        let mut a_lines = vec![
            json!({"label":"system-recovery-A-2tb","start":trigger+5,"end":trigger+900,"mode":"sequential","unattended":true,"outcome":"clean","exit":0}),
        ];
        let mut b_lines = vec![
            json!({"label":"system-recovery-B-2tb","start":trigger+905,"end":trigger+1800,"mode":"sequential","unattended":true,"outcome":"clean","exit":0}),
        ];
        for i in 0..25 {
            let s = trigger + 10_000 + i * 1000;
            a_lines.push(json!({"label":"system-recovery-A-2tb","start":s,"end":s+10,"mode":null,"unattended":false,"outcome":"clean","exit":0}));
            b_lines.push(json!({"label":"system-recovery-B-2tb","start":s,"end":s+10,"mode":null,"unattended":false,"outcome":"clean","exit":0}));
        }
        let reads = Scripted {
            history: [
                ("system-recovery-A-2tb", Ok(a_lines)),
                ("system-recovery-B-2tb", Ok(b_lines)),
            ]
            .into(),
            units: fired_pair_units(trigger, trigger + 2, trigger + 1801),
            ..Default::default()
        };
        let j = status_json(
            &cfg,
            &Ok(None),
            &host(),
            "2026-10-09",
            trigger + 50_000,
            &reads,
        );
        assert_eq!(j["pair"]["schedule"]["state"], "fired");
        assert!(
            j["pair"]["schedule"]["detail"]
                .as_str()
                .unwrap()
                .starts_with("clean (exit 0)"),
            "{}",
            j["pair"]["schedule"]["detail"]
        );
        assert_eq!(
            j["drives"][0]["history"].as_array().unwrap().len(),
            20,
            "display cut unchanged"
        );
    }

    #[test]
    fn an_open_window_firing_reads_its_own_line_through_the_status_document() {
        // The service's exec readings are an earlier run's: the window after
        // the trigger is open-ended, and a later Now session's failure in it
        // is not this firing's outcome (bd in41).
        let cfg = two_mirrors_and_a_primary();
        let trigger = 1_791_000_000;
        let line = |start: i64, unattended: bool, outcome: &str, exit: i64| json!({"label":"system-recovery-A-2tb","start":start,"end":start+60,"mode":null,"unattended":unattended,"outcome":outcome,"exit":exit});
        let reads = Scripted {
            history: [(
                "system-recovery-A-2tb",
                Ok(vec![
                    line(trigger - 5000, true, "stopped", 7),
                    line(trigger + 5, true, "clean", 0),
                    line(trigger + 9000, false, "kept", 3),
                ]),
            )]
            .into(),
            units: fired_pair_units(trigger, trigger - 5000, trigger - 4000),
            ..Default::default()
        };
        let j = status_json(
            &cfg,
            &Ok(None),
            &host(),
            "2026-10-09",
            trigger + 50_000,
            &reads,
        );
        assert_eq!(j["pair"]["schedule"]["state"], "fired");
        assert_eq!(j["pair"]["schedule"]["detail"], "clean (exit 0)");
    }

    #[test]
    fn a_two_drive_runs_lock_line_holds_both_drives_and_the_pair() {
        let cfg = two_mirrors_and_a_primary();
        let line = "recovery-os VM session system-recovery-A-2tb+system-recovery-B-2tb pid 4242";
        // The helper's job holds the pair: both drives and the pair are it.
        let job = Scripted {
            job: Some("job-9".into()),
            lock: Some(line.into()),
            ..Default::default()
        };
        let j = status_json(&cfg, &Ok(None), &host(), "2026-10-08", 1_791_500_000, &job);
        for d in j["drives"].as_array().unwrap() {
            assert_eq!(d["session"]["by"], "job:job-9", "{d}");
        }
        assert_eq!(j["pair"]["session"]["by"], "job:job-9");
        // Run from the CLI (no job): other, on both drives and the pair.
        let cli = Scripted {
            lock: Some(line.into()),
            ..Default::default()
        };
        let j = status_json(&cfg, &Ok(None), &host(), "2026-10-08", 1_791_500_000, &cli);
        for d in j["drives"].as_array().unwrap() {
            assert_eq!(d["session"]["by"], format!("other:{line}"), "{d}");
        }
        assert_eq!(j["pair"]["session"]["by"], format!("other:{line}"));
        // A one-drive line holds that drive only, never the pair; a label
        // that merely starts like another is not it.
        let one = Scripted {
            lock: Some("recovery-os VM session system-recovery-A-2tb pid 1".into()),
            ..Default::default()
        };
        let j = status_json(&cfg, &Ok(None), &host(), "2026-10-08", 1_791_500_000, &one);
        assert!(j["drives"][0]["session"]["by"].is_string());
        assert!(j["drives"][1]["session"].is_null());
        assert!(j["pair"]["session"].is_null());
        assert_eq!(
            holder_labels("recovery-os VM session system-recovery-A-2tbX+other pid 1"),
            ["system-recovery-A-2tbX", "other"]
        );
        assert!(holder_labels("backup pid 7").is_empty());
    }

    #[test]
    fn an_unreadable_schedule_service_is_a_session_error_never_no_session() {
        let cfg = two_mirrors_and_a_primary();
        let both = format!("{UNIT_PREFIX}both.service");
        let mut units = HashMap::new();
        units.insert(
            format!("{UNIT_PREFIX}system-recovery-A-2tb.service"),
            Err("systemctl show failed (scripted)".to_string()),
        );
        units.insert(both.clone(), Err("bus unreachable (scripted)".to_string()));
        let reads = Scripted {
            units,
            ..Default::default()
        };
        let j = status_json(
            &cfg,
            &Ok(None),
            &host(),
            "2026-10-08",
            1_791_500_000,
            &reads,
        );
        let a = &j["drives"][0];
        assert!(a["session"].is_null());
        let e = a["session_error"].as_str().unwrap_or_else(|| panic!("{a}"));
        assert!(e.contains("show failed (scripted)"), "{e}");
        let b = &j["drives"][1];
        assert!(
            b["session_error"]
                .as_str()
                .unwrap()
                .contains("bus unreachable"),
            "B is covered by the pair's service: {b}"
        );
        assert!(j["pair"]["session"].is_null());
        assert!(
            j["pair"]["session_error"]
                .as_str()
                .unwrap()
                .contains("bus unreachable")
        );
    }

    #[test]
    fn a_drive_s_holder_record_counts_only_while_its_holder_runs_for_that_disk() {
        let dir = tempfile::tempdir().unwrap();
        let (state, proc_dir) = (dir.path().join("state"), dir.path().join("proc"));
        std::fs::create_dir_all(&state).unwrap();
        let dev = "/dev/disk/by-id/ata-ST2000DM008-2FR102_SERIAL04";
        let label = "system-recovery-A-2tb";
        let proc_with = |pid: u32, cmdline: &str| {
            std::fs::create_dir_all(proc_dir.join(pid.to_string())).unwrap();
            std::fs::write(proc_dir.join(format!("{pid}/cmdline")), cmdline).unwrap();
        };
        let record =
            |text: &str| std::fs::write(state.join(format!("{label}.holder")), text).unwrap();

        assert_eq!(
            session_holder_at(&state, &proc_dir, label),
            Ok(None),
            "no record"
        );

        let scope = "das-recovery-os-holder-system-recovery-A-2tb.scope";
        record(&format!("104573\n{dev}\n{scope}\n"));
        assert_eq!(
            session_holder_at(&state, &proc_dir, label),
            Ok(None),
            "a holder gone: its record names nobody"
        );
        proc_with(
            104573,
            &format!("/usr/bin/btrdasd\0recovery-os\0hold-disk\0--device\0{dev}\0"),
        );
        assert_eq!(
            session_holder_at(&state, &proc_dir, label),
            Ok(Some(format!("holder pid 104573 ({scope})"))),
        );

        proc_with(104573, "/usr/bin/sleep\0infinity\0");
        assert_eq!(
            session_holder_at(&state, &proc_dir, label),
            Ok(None),
            "a recycled pid is not the holder"
        );
        proc_with(
            104573,
            "/usr/bin/btrdasd\0recovery-os\0hold-disk\0--device\0/dev/disk/by-id/other\0",
        );
        assert_eq!(
            session_holder_at(&state, &proc_dir, label),
            Ok(None),
            "a holder of another disk is not this drive's"
        );

        // Gone is "no holder"; a cmdline that cannot be read is not (a
        // directory: unreadable for root as well).
        std::fs::remove_file(proc_dir.join("104573/cmdline")).unwrap();
        std::fs::create_dir(proc_dir.join("104573/cmdline")).unwrap();
        let e = session_holder_at(&state, &proc_dir, label).unwrap_err();
        assert!(
            e.contains("104573"),
            "an unreadable cmdline is an error: {e}"
        );
        std::fs::remove_dir(proc_dir.join("104573/cmdline")).unwrap();

        // Each line refused on its own, beside the others well formed.
        for (bad, why) in [
            (format!("not-a-pid\n{dev}\n{scope}\n"), "names no pid"),
            (format!("\n{dev}\n{scope}\n"), "names no pid"),
            (format!("104573\n\n{scope}\n"), "names no disk"),
        ] {
            record(&bad);
            let e = session_holder_at(&state, &proc_dir, label).unwrap_err();
            assert!(e.contains(why), "{bad:?}: {e}");
        }

        std::fs::remove_file(state.join(format!("{label}.holder"))).unwrap();
        std::fs::create_dir(state.join(format!("{label}.holder"))).unwrap();
        assert!(
            session_holder_at(&state, &proc_dir, label).is_err(),
            "an unreadable record is an error, never no holder"
        );
    }

    #[test]
    fn a_drive_whose_own_holder_runs_has_a_session_whatever_the_lock_line_names() {
        // qld5, 2026-10-21: a cancelled two-drive run kept both sessions;
        // the lock line named only B, then nothing once B's session ended,
        // while A's holder still ran. A must stay a session, and endable.
        let cfg = two_mirrors_and_a_primary();
        let a_holder = "holder pid 104573 (das-recovery-os-holder-system-recovery-A-2tb.scope)";
        for lock in [
            Some("recovery-os VM session system-recovery-B-2tb pid 104576".to_string()),
            Some("an unknown holder".to_string()),
        ] {
            let mut holders = HashMap::new();
            holders.insert("system-recovery-A-2tb", Ok(Some(a_holder.to_string())));
            let reads = Scripted {
                lock: lock.clone(),
                holders,
                domain: Some("shut off".into()),
                ..Default::default()
            };
            let j = status_json(
                &cfg,
                &Ok(None),
                &host(),
                "2026-10-21",
                1_792_614_000,
                &reads,
            );
            let a = &j["drives"][0];
            assert_eq!(
                a["session"]["by"],
                format!("other:{a_holder}"),
                "{lock:?}: {a}"
            );
            assert_eq!(a["session"]["domain_state"], "shut off");
            assert!(a["session_error"].is_null(), "{lock:?}: {a}");
        }
    }

    #[test]
    fn a_job_is_credited_only_with_the_drive_the_lock_names_never_one_held_by_its_own_holder() {
        // A kept; a Now session job for B starts (and will refuse at the
        // lock): A is not that job's, or End session on A would point at
        // Cancel, which cancels B's job (review of qld5).
        let cfg = two_mirrors_and_a_primary();
        let a_holder = "holder pid 104573 (das-recovery-os-holder-system-recovery-A-2tb.scope)";
        let mut holders = HashMap::new();
        holders.insert("system-recovery-A-2tb", Ok(Some(a_holder.to_string())));
        let reads = Scripted {
            lock: Some("recovery-os VM session system-recovery-B-2tb pid 4242".into()),
            holders,
            job: Some("job-9".into()),
            ..Default::default()
        };
        let j = status_json(
            &cfg,
            &Ok(None),
            &host(),
            "2026-10-21",
            1_792_614_000,
            &reads,
        );
        assert_eq!(j["drives"][0]["session"]["by"], format!("other:{a_holder}"));
        assert_eq!(j["drives"][1]["session"]["by"], "job:job-9");
    }

    #[test]
    fn a_drive_named_only_by_a_dead_holder_s_record_has_no_session() {
        // Both sessions kept, the recorded one's holder killed: the lock's
        // reader says so, and only the drive whose holder lives is a session
        // to end (bd 56lh).
        let cfg = two_mirrors_and_a_primary();
        let b_holder = "holder pid 104576 (das-recovery-os-holder-system-recovery-B-2tb.scope)";
        let reads = Scripted {
            lock: Some(
                "an unknown holder (the last recorded holder, recovery-os VM session system-recovery-A-2tb pid 104573, is no longer running)".into(),
            ),
            holders: HashMap::from([("system-recovery-B-2tb", Ok(Some(b_holder.to_string())))]),
            ..Default::default()
        };
        let j = status_json(
            &cfg,
            &Ok(None),
            &host(),
            "2026-10-21",
            1_792_614_000,
            &reads,
        );
        assert!(j["drives"][0]["session"].is_null(), "{}", j["drives"][0]);
        assert_eq!(j["drives"][1]["session"]["by"], format!("other:{b_holder}"));
    }

    #[test]
    fn an_unreadable_holder_record_is_a_session_error_never_no_session() {
        let cfg = two_mirrors_and_a_primary();
        let mut holders = HashMap::new();
        holders.insert(
            "system-recovery-A-2tb",
            Err("permission denied (scripted)".to_string()),
        );
        let reads = Scripted {
            holders,
            ..Default::default()
        };
        let j = status_json(
            &cfg,
            &Ok(None),
            &host(),
            "2026-10-21",
            1_792_614_000,
            &reads,
        );
        let a = &j["drives"][0];
        assert!(a["session"].is_null(), "{a}");
        let e = a["session_error"].as_str().unwrap_or_else(|| panic!("{a}"));
        assert!(e.contains("permission denied (scripted)"), "{e}");
        assert!(e.contains("system-recovery-A-2tb"), "names the drive: {e}");
        assert!(
            j["drives"][1]["session_error"].is_null(),
            "B's record read fine"
        );
    }

    #[test]
    fn an_unreadable_lock_probe_is_a_session_error_never_no_session() {
        let cfg = two_mirrors_and_a_primary();
        let why = "unknown: /proc/locks cannot be read to check the maintenance lock: \
                   permission denied (scripted)";
        let reads = Scripted {
            lock: Some(why.to_string()),
            ..Default::default()
        };
        let j = status_json(
            &cfg,
            &Ok(None),
            &host(),
            "2026-10-08",
            1_791_500_000,
            &reads,
        );
        for (name, doc) in [
            ("drive A", &j["drives"][0]),
            ("drive B", &j["drives"][1]),
            ("pair", &j["pair"]),
        ] {
            assert!(doc["session"].is_null(), "{name}: missing is null: {doc}");
            let e = doc["session_error"]
                .as_str()
                .unwrap_or_else(|| panic!("{name}: no session_error: {doc}"));
            assert!(e.contains("permission denied (scripted)"), "{name}: {e}");
            assert!(
                e.contains("cannot tell whether a session holds"),
                "{name}: wording for a tooltip: {e}"
            );
        }
    }

    #[test]
    fn a_lock_probe_failure_beside_an_unreadable_unit_reports_both() {
        let cfg = two_mirrors_and_a_primary();
        let mut units = HashMap::new();
        units.insert(
            format!("{UNIT_PREFIX}both.service"),
            Err("bus unreachable (scripted)".to_string()),
        );
        let reads = Scripted {
            units,
            lock: Some("unknown: the lock is gone (scripted)".to_string()),
            ..Default::default()
        };
        let j = status_json(
            &cfg,
            &Ok(None),
            &host(),
            "2026-10-08",
            1_791_500_000,
            &reads,
        );
        for doc in [&j["drives"][0], &j["pair"]] {
            let e = doc["session_error"].as_str().unwrap();
            assert!(e.contains("bus unreachable"), "{e}");
            assert!(e.contains("the lock is gone (scripted)"), "{e}");
        }
    }

    #[test]
    fn a_holder_line_is_not_a_probe_failure_by_shape_alone() {
        // An identity is a holder, even one that merely mentions unknown.
        assert_eq!(
            lock_probe_failure(Some("backup-run.sh pid 7 (unknown: x)")),
            None
        );
        assert_eq!(lock_probe_failure(None), None);
        assert!(
            lock_probe_failure(Some("unknown: why"))
                .unwrap()
                .contains("why")
        );
    }

    /// The GUI's contract: gui/tests/fixtures/recovery-status.json IS this
    /// output. Regenerate with RECOVERY_FIXTURE_WRITE=1; otherwise the
    /// committed file must equal it byte for byte, so a key or wording
    /// change on either side fails here and in gui-smoketest.
    #[test]
    fn the_gui_fixture_is_this_status_document() {
        let cfg = two_mirrors_and_a_primary();
        let state = Ok(Some(state_v(
            4,
            &[(
                "system-recovery-A-2tb",
                stored_drive(agent_at_boot(), BootVerdict::May, Some(uuid_a())),
            )],
        )));
        let mut units = HashMap::new();
        units.insert(
            "das-recovery-os-update-system-recovery-A-2tb.timer".to_string(),
            // A missed timer with no OnCalendar renders without any local
            // time: the fixture must be the same in every time zone (CI
            // runs in UTC, the author's host does not).
            Ok(UnitFacts {
                exists: true,
                active_state: "inactive".into(),
                ..Default::default()
            }),
        );
        units.insert(
            "das-recovery-os-update-gone-3tb.timer".to_string(),
            // No elapse time either: the fixture is the same in every zone.
            Ok(UnitFacts {
                exists: true,
                active_state: "inactive".into(),
                ..Default::default()
            }),
        );
        units.insert(
            "das-recovery-os-update-gone-3tb.service".to_string(),
            Ok(UnitFacts {
                exists: true,
                active_state: "inactive".into(),
                ..Default::default()
            }),
        );
        units.insert(
            "das-recovery-os-update-system-recovery-A-2tb.service".to_string(),
            Ok(UnitFacts {
                exists: true,
                active_state: "inactive".into(),
                exec_start: Some(
                    "/usr/lib/das-backup/recovery-os-vm.sh session system-recovery-A-2tb --unattended --wait-lock 180"
                        .into(),
                ),
                ..Default::default()
            }),
        );
        units.insert(
            "das-recovery-os-update-system-recovery-B-2tb.timer".to_string(),
            Err("systemctl show failed: Connection refused".into()),
        );
        units.insert(
            "das-recovery-os-update-system-recovery-B-2tb.service".to_string(),
            Err("systemctl show failed: Connection refused".into()),
        );
        let reads = Scripted {
            clean: [
                ("system-recovery-A-2tb", Ok(2)),
                (
                    "system-recovery-B-2tb",
                    Err("history cannot be read: line 3 is not JSON".into()),
                ),
            ]
            .into(),
            history: [
                (
                    "system-recovery-A-2tb",
                    Ok(vec![
                        json!({"label":"system-recovery-A-2tb","start":1_791_300_000,"end":1_791_300_310,"mode":null,"unattended":true,"outcome":"clean","exit":0,"overridden":false,"kernel":"7.2.9-1-cachyos","stopped_at":null}),
                        json!({"label":"system-recovery-A-2tb","start":1_791_400_000,"end":1_791_400_290,"mode":null,"unattended":true,"outcome":"clean","exit":0,"overridden":false,"kernel":"7.2.9-1-cachyos","stopped_at":null}),
                    ]),
                ),
                (
                    "system-recovery-B-2tb",
                    Err("history cannot be read: line 3 is not JSON".into()),
                ),
            ]
            .into(),
            units,
            // A timer left behind by a drive no longer in the configuration.
            bases: Some(Ok(vec![
                "das-recovery-os-update-system-recovery-A-2tb".into(),
                "das-recovery-os-update-gone-3tb".into(),
            ])),
            lock: Some("recovery-os VM session system-recovery-A-2tb pid 4242".into()),
            domain: Some("running".into()),
            job: Some("job-7".into()),
            ..Default::default()
        };
        let j = status_json(&cfg, &state, &host(), "2026-10-09", 1_791_500_000, &reads);
        let text = serde_json::to_string_pretty(&j).unwrap() + "\n";
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../gui/tests/fixtures/recovery-status.json"
        );
        if std::env::var_os("RECOVERY_FIXTURE_WRITE").is_some() {
            std::fs::write(path, &text).unwrap();
        }
        let on_disk = std::fs::read_to_string(path).unwrap_or_default();
        assert_eq!(
            on_disk, text,
            "the fixture is stale: RECOVERY_FIXTURE_WRITE=1 cargo test the_gui_fixture"
        );
    }

    /// Final review of 8249 stage 3, Important 1: inside the service's run
    /// window every line belongs to this firing, and a pair writes one per
    /// drive; the pair's detail must show the failure, not drive A's clean.
    #[test]
    fn a_pair_firing_whose_second_drive_failed_reads_the_failure_not_the_first_drives_clean() {
        let cfg = two_mirrors_and_a_primary();
        let trigger = 1_791_000_000;
        let a = vec![
            json!({"label":"system-recovery-A-2tb","start":trigger+5,"end":trigger+900,"mode":"sequential","unattended":true,"outcome":"clean","exit":0}),
        ];
        let b = vec![
            json!({"label":"system-recovery-B-2tb","start":trigger+905,"end":trigger+1300,"mode":"sequential","unattended":true,"outcome":"stopped","exit":7}),
        ];
        let reads = Scripted {
            history: [
                ("system-recovery-A-2tb", Ok(a)),
                ("system-recovery-B-2tb", Ok(b)),
            ]
            .into(),
            units: fired_pair_units(trigger, trigger + 2, trigger + 1301),
            ..Default::default()
        };
        let j = status_json(
            &cfg,
            &Ok(None),
            &host(),
            "2026-10-09",
            trigger + 50_000,
            &reads,
        );
        assert_eq!(j["pair"]["schedule"]["state"], "fired");
        assert_eq!(
            j["pair"]["schedule"]["detail"], "stopped (exit 7)",
            "{}",
            j["pair"]["schedule"]["detail"]
        );
    }
}
