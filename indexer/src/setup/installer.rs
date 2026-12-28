// Installer module — install, uninstall, upgrade, and check modes.
// Orchestrates config saving, template generation, file writing, and manifest tracking.

use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::time::Duration;

use buttered_dasd::maintenance::MaintenanceHeld;

use crate::setup::config::{Config, legacy_local_docs_dir, local_docs_dir};
use crate::setup::templates::{GeneratedFiles, SCRUB_IO_CLASS, SCRUB_IO_LEVEL, SCRUB_NICE};

const CONFIG_FILE: &str = "/etc/das-backup/config.toml";
const MANIFEST_FILE: &str = "/etc/das-backup/.manifest";

/// The root `upgrade` looks below for the backup units older versions installed
/// ([`super::retired_units`]): the host's own. A constant so that a test can pin
/// it, which `upgrade` itself, running the host's `systemctl` under the host's
/// locks, does not allow: a root that named no real directory would turn the
/// cleanup into a silent no-op — every path absent, nothing said — and no test
/// on a scratch root could tell.
const RETIRE_ROOT: &str = "/";

const SYSTEMCTL: &str = "systemctl";

/// How the installer reaches the host's service manager: one `systemctl`
/// invocation per call, given its arguments. A parameter rather than a direct
/// call so the decisions built on it — which units, in which order, and what a
/// failure does to the result — can be exercised without touching the host.
type UnitRunner<'a> = &'a dyn Fn(&[&str]) -> Result<(), String>;

/// Whether the configured mail relay answers. See `relay_reachable`.
type RelayProbe<'a> = &'a dyn Fn(&Config) -> bool;

/// Regenerate and install every managed file for a config, under setup's
/// locks — `install` on the host, a recorder in tests.
pub type Installer<'a> = &'a dyn Fn(&Config, &SetupLocks) -> Result<(), Box<dyn std::error::Error>>;

/// Remove what older versions installed and this one no longer does, saying
/// what it removed and kept — [`super::retired_units`] under `/` on the host,
/// a recorder in tests.
type Retirer<'a> = &'a dyn Fn(&mut dyn FnMut(String)) -> Result<(), String>;

/// Run a command for its exit status, returning a description of the failure
/// instead of discarding it.
///
/// Every `systemctl` call site used to be
/// `let _ = Command::new("systemctl")...status()`, so `install()` returned
/// `Ok(())` whether or not a single timer had been enabled. Installing the
/// schedule is the entire purpose of the command: a masked unit, a malformed
/// generated unit, or systemctl being unavailable produced a clean "install
/// complete" and **no scheduled backup, no scheduled scrub, and no drift check
/// ever running**, with nothing to surface it until someone noticed the
/// absence of the 03:00 report.
/// bd DAS-Backup-Manager-nsp (finding #5).
fn command_status(program: &str, args: &[&str]) -> Result<(), String> {
    match std::process::Command::new(program).args(args).status() {
        Ok(st) if st.success() => Ok(()),
        Ok(st) => Err(format!("{program} {} exited with {}", args.join(" "), st)),
        Err(e) => Err(format!(
            "{program} {} could not be run: {e}",
            args.join(" ")
        )),
    }
}

/// `command_status`, given at most `limit` to return. A command still running
/// then is killed and reaped, and reported as not having returned. Only the
/// client is killed: work it asked a service to do — systemd's restart job —
/// goes on without it.
fn command_status_within(program: &str, args: &[&str], limit: Duration) -> Result<(), String> {
    let command = std::iter::once(program)
        .chain(args.iter().copied())
        .collect::<Vec<_>>()
        .join(" ");
    // Its stderr is kept for the error, never printed: a refusal the caller
    // then recovers from (a RefuseManualStop unit restarted by signal) printed
    // systemd's "Operation refused" above the line saying it worked (bd
    // DAS-Backup-Manager-sp78.16). A thread drains it, so a child that writes
    // much cannot block on a full pipe while this waits.
    let mut child = std::process::Command::new(program)
        .args(args)
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("{command} could not be run: {e}"))?;
    let drain = child.stderr.take().map(|mut err| {
        std::thread::spawn(move || {
            let mut text = String::new();
            let _ = std::io::Read::read_to_string(&mut err, &mut text);
            text
        })
    });
    let said = move || {
        drain
            .and_then(|t| t.join().ok())
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty())
            .map(|t| format!(": {t}"))
            .unwrap_or_default()
    };
    let deadline = std::time::Instant::now() + limit;
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Ok(()),
            Ok(Some(status)) => return Err(format!("{command} exited with {status}{}", said())),
            Ok(None) if std::time::Instant::now() >= deadline => {
                // Already returning an error; a kill that fails means it exited.
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "{command} did not return within {} s",
                    limit.as_secs()
                ));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(e) => return Err(format!("{command}: cannot wait for it: {e}")),
        }
    }
}

/// Run one `udevadm` verb, returning a description of the failure.
fn run_udevadm(args: &[&str]) -> Result<(), String> {
    command_status("udevadm", args)
}

/// Make the freshly written udisks-ignore rule take effect on devices that are
/// already attached. Not fatal — the rule file is in place and applies on the
/// next attach or boot — but never silent: until it applies, a desktop login
/// can still automount the targets.
fn apply_udev_rules(config: &Config) {
    let steps: [&[&str]; 2] = [
        &["control", "--reload"],
        &["trigger", "--action=change", "--subsystem-match=block"],
    ];
    for args in steps {
        if let Err(e) = run_udevadm(args) {
            eprintln!(
                "Warning: {e} — the udisks-ignore and recovery-ESP name rules are installed \
                 but not yet applied to attached drives; they take effect on the next boot"
            );
            return;
        }
    }
    // The scheduler rule, re-applied to the target drives alone, with its own
    // warning: the broad trigger above covers every block device for the
    // udisks rule, and this one must not depend on it (bd su1b.4).
    if let Some(args) = io_scheduler_trigger_args(config) {
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        if let Err(e) = run_udevadm(&args) {
            eprintln!(
                "Warning: {e} — the I/O-scheduler rule is installed but not yet \
                 applied to attached drives; it takes effect at their next add/change event"
            );
        }
    }
}

/// How one backup target appears to udisks2, per `udevadm info --export-db`.
#[derive(Debug, PartialEq, Eq)]
pub struct TargetExposure {
    pub label: String,
    /// Member devices carrying `UDISKS_IGNORE=1`.
    pub hidden: Vec<String>,
    /// Member devices udisks2 can see, and a desktop session can automount.
    pub exposed: Vec<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum ExposureVerdict {
    Hidden,
    Exposed,
    /// No attached device matched. Says nothing about whether the rule works.
    NotAttached,
}

impl TargetExposure {
    pub fn verdict(&self) -> ExposureVerdict {
        if !self.exposed.is_empty() {
            ExposureVerdict::Exposed
        } else if self.hidden.is_empty() {
            ExposureVerdict::NotAttached
        } else {
            ExposureVerdict::Hidden
        }
    }
}

/// Sort every attached member device of every configured target into hidden
/// or exposed. A device belongs to a target when it holds a btrfs filesystem
/// and either its drive serial is one of the target's, or its filesystem UUID
/// is the target's `mount_uuid` — the same two identities the generated rule
/// matches on, read back from what udev actually applied.
pub fn udisks_exposure(export_db: &str, config: &Config) -> Vec<TargetExposure> {
    let mut found: Vec<TargetExposure> = config
        .targets
        .iter()
        .map(|t| TargetExposure {
            label: t.label.clone(),
            hidden: Vec::new(),
            exposed: Vec::new(),
        })
        .collect();

    for record in export_db.split("\n\n") {
        let prop = |key: &str| {
            record
                .lines()
                .filter_map(|l| l.strip_prefix("E: "))
                .find_map(|kv| kv.strip_prefix(key).and_then(|v| v.strip_prefix('=')))
        };
        if prop("SUBSYSTEM") != Some("block") || prop("ID_FS_TYPE") != Some("btrfs") {
            continue;
        }
        let Some(devname) = prop("DEVNAME") else {
            continue;
        };
        let serial = prop("ID_SERIAL_SHORT");
        let uuid = prop("ID_FS_UUID");
        let ignored = prop("UDISKS_IGNORE") == Some("1");

        for (target, slot) in config.targets.iter().zip(found.iter_mut()) {
            let by_serial =
                serial.is_some_and(|s| target.effective_serials().iter().any(|t| t == s));
            let by_uuid = uuid.is_some() && uuid == target.mount_uuid.as_deref();
            if by_serial || by_uuid {
                if ignored {
                    slot.hidden.push(devname.to_string());
                } else {
                    slot.exposed.push(devname.to_string());
                }
            }
        }
    }
    for slot in &mut found {
        slot.hidden.sort();
        slot.exposed.sort();
    }
    found
}

/// The installed rule file's text; `None` when there is no such file.
fn read_installed_io_rule(path: &Path) -> Result<Option<String>, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

/// The lines `setup --check` prints about the I/O-scheduler udev rule: the
/// installed file against what setup would write now (bd
/// `DAS-Backup-Manager-su1b.4`). A file that could not be read is reported as
/// not checked, never as current.
pub fn io_scheduler_rule_report(
    installed: Result<Option<String>, String>,
    config: &Config,
) -> Vec<CheckLine> {
    let path = crate::setup::templates::UDEV_IO_SCHEDULER_RULES;
    let fix = || CheckLine::more("  Fix with: sudo btrdasd setup --upgrade");
    let installed = match installed {
        Ok(text) => text,
        Err(e) => {
            return vec![CheckLine::warn(format!(
                "I/O scheduler rule NOT checked: {e}"
            ))];
        }
    };
    let expected = crate::setup::templates::render_udev_io_scheduler(config);
    match (expected, installed) {
        (None, None) => {
            vec![CheckLine::ok(
                "I/O scheduler not pinned by udev ([das].io_scheduler is empty)",
            )]
        }
        (None, Some(_)) => vec![
            CheckLine::fail(format!(
                "I/O scheduler rule {path} is STALE — [das].io_scheduler is empty"
            )),
            fix(),
        ],
        (Some(_), None) => vec![
            CheckLine::fail(format!("I/O scheduler rule {path} MISSING")),
            fix(),
        ],
        (Some(want), Some(have)) if want == have => vec![CheckLine::ok(format!(
            "I/O scheduler rule current ({} pinned on the target drives at every add/change)",
            config.das.io_scheduler
        ))],
        (Some(_), Some(_)) => vec![
            CheckLine::fail(format!(
                "I/O scheduler rule {path} is STALE — it differs from what setup would write"
            )),
            fix(),
        ],
    }
}

/// The scheduler a `queue/scheduler` file names as active: the bracketed word
/// of `mq-deadline kyber [bfq] none`.
pub fn active_scheduler(text: &str) -> Option<String> {
    let rest = text.split('[').nth(1)?;
    let name = rest.split(']').next()?.trim();
    (!name.is_empty()).then(|| name.to_string())
}

/// The `udevadm trigger` arguments that re-apply the scheduler rule on the
/// target drives and nothing else: a change event for each whole disk whose
/// serial the config names. `None` when no scheduler is configured or no
/// configured serial is safe to name.
pub fn io_scheduler_trigger_args(config: &Config) -> Option<Vec<String>> {
    if config.das.io_scheduler.is_empty() {
        return None;
    }
    let mut serials: Vec<String> = Vec::new();
    for serial in config.targets.iter().flat_map(|t| t.effective_serials()) {
        if crate::setup::templates::is_udev_safe_value(&serial) && !serials.contains(&serial) {
            serials.push(serial);
        }
    }
    if serials.is_empty() {
        return None;
    }
    let mut args = vec![
        "trigger".to_string(),
        "--action=change".to_string(),
        "--subsystem-match=block".to_string(),
    ];
    args.extend(
        serials
            .into_iter()
            .map(|s| format!("--property-match=ID_SERIAL_SHORT={s}")),
    );
    Some(args)
}

/// The lines `setup --check` prints about the scheduler each attached target
/// drive is on right now, read from the kernel (`active` is given a drive's
/// udev `P:` path) rather than from the rule file: a rule that is current and
/// was never applied would otherwise read as working. Empty when no scheduler
/// is configured.
pub fn io_scheduler_live_report(
    export_db: &Result<String, String>,
    active: &dyn Fn(&str) -> Result<String, String>,
    config: &Config,
) -> Vec<CheckLine> {
    let want = config.das.io_scheduler.as_str();
    if want.is_empty() {
        return Vec::new();
    }
    let db = match export_db {
        Ok(db) => db,
        Err(e) => {
            return vec![CheckLine::warn(format!(
                "I/O scheduler of the drives NOT checked: {e}"
            ))];
        }
    };
    let serials: Vec<String> = config
        .targets
        .iter()
        .flat_map(|t| t.effective_serials())
        .collect();
    let mut lines = Vec::new();
    let mut off = false;
    let mut found = false;
    for record in db.split("\n\n") {
        let prop = |key: &str| {
            record
                .lines()
                .filter_map(|l| l.strip_prefix("E: "))
                .find_map(|kv| kv.strip_prefix(key).and_then(|v| v.strip_prefix('=')))
        };
        let devpath = record.lines().find_map(|l| l.strip_prefix("P: "));
        if prop("SUBSYSTEM") != Some("block") || prop("DEVTYPE") != Some("disk") {
            continue;
        }
        let (Some(devpath), Some(devname), Some(serial)) =
            (devpath, prop("DEVNAME"), prop("ID_SERIAL_SHORT"))
        else {
            continue;
        };
        if !serials.iter().any(|s| s == serial) {
            continue;
        }
        found = true;
        match active(devpath) {
            Ok(text) => match active_scheduler(&text) {
                Some(now) if now == want => {
                    lines.push(CheckLine::ok(format!("Drive {devname} runs {now}")))
                }
                Some(now) => {
                    off = true;
                    lines.push(CheckLine::fail(format!(
                        "Drive {devname} runs {now}, not {want}"
                    )));
                }
                None => lines.push(CheckLine::warn(format!(
                    "Drive {devname} scheduler NOT read: no active one listed"
                ))),
            },
            Err(e) => lines.push(CheckLine::warn(format!(
                "Drive {devname} scheduler NOT read: {e}"
            ))),
        }
    }
    if !found {
        lines.push(CheckLine::warn(
            "No target drive attached — their I/O scheduler could not be checked",
        ));
    }
    if off {
        lines.push(CheckLine::more("  Fix with: sudo btrdasd setup --upgrade"));
    }
    lines
}

/// The BTRFS filesystem UUIDs udev reports on the drives carrying any of
/// `serials` — the identity a target without `mount_uuid` would be given.
/// Read from udev's database for the serials the config names; nothing is
/// enumerated or acted on. Only BTRFS is considered, so a recovery drive's
/// own ESP can never be offered.
fn btrfs_uuids_for_serials(export_db: &str, serials: &[String]) -> Vec<String> {
    let mut uuids: Vec<String> = Vec::new();
    for record in export_db.split("\n\n") {
        let prop = |key: &str| {
            record
                .lines()
                .filter_map(|l| l.strip_prefix("E: "))
                .find_map(|kv| kv.strip_prefix(key).and_then(|v| v.strip_prefix('=')))
        };
        if prop("SUBSYSTEM") != Some("block") || prop("ID_FS_TYPE") != Some("btrfs") {
            continue;
        }
        let ours = prop("ID_SERIAL_SHORT").is_some_and(|s| serials.iter().any(|t| t == s));
        if let (true, Some(uuid)) = (ours, prop("ID_FS_UUID"))
            && !uuids.iter().any(|u| u == uuid)
        {
            uuids.push(uuid.to_string());
        }
    }
    uuids
}

/// The lines `setup --check` prints about targets that have no `mount_uuid`
/// (bd DAS-Backup-Manager-9v2, -arx). Without one, the CLI and the GUI find
/// the target by drive serial only and verify only that its mount path is a
/// mount point, not which filesystem is mounted there. Where udev knows the
/// target's filesystem, the line to add is printed; `setup` never writes it
/// into an existing config by itself.
pub fn mount_uuid_report(export_db: &Result<String, String>, config: &Config) -> Vec<CheckLine> {
    let mut lines = Vec::new();
    for target in config
        .targets
        .iter()
        .filter(|t| t.mount_uuid.as_deref().is_none_or(str::is_empty))
    {
        lines.push(CheckLine::warn(format!(
            "Target {} has no mount_uuid — found by drive serial only, and verified only \
             as a mount point, not as its filesystem",
            target.label
        )));
        let serials = target.effective_serials();
        let hint = match export_db {
            Err(e) => format!("  Its filesystem UUID could not be looked up: {e}"),
            Ok(db) => match btrfs_uuids_for_serials(db, &serials).as_slice() {
                [] => "  Its drive is not attached (or holds no BTRFS filesystem) — attach it \
                       and run setup --check again to read its UUID"
                    .to_string(),
                [uuid] => format!(
                    "  Its filesystem has UUID {uuid} — add  mount_uuid = \"{uuid}\"  to its \
                     [[target]] in config.toml"
                ),
                many => format!(
                    "  Its drives carry more than one BTRFS filesystem ({}) — set mount_uuid \
                     by hand",
                    many.join(", ")
                ),
            },
        };
        lines.push(CheckLine::more(hint));
    }
    lines
}

/// Run a command and return its stdout, or a description of why there is none.
/// A command that ran and failed is an error, never an empty answer.
fn command_stdout(program: &str, args: &[&str]) -> Result<String, String> {
    match std::process::Command::new(program).args(args).output() {
        Ok(out) if out.status.success() => Ok(String::from_utf8_lossy(&out.stdout).into_owned()),
        Ok(out) => Err(format!(
            "{program} {} exited with {}",
            args.join(" "),
            out.status
        )),
        Err(e) => Err(format!("{program} could not be run: {e}")),
    }
}

/// The lines `setup --check` prints about `das-scrub.service`'s priority, given
/// what `systemctl show -p LoadState,Nice,IOSchedulingClass,IOSchedulingPriority`
/// said.
///
/// The effective values are compared with those the generated unit carries
/// ([`SCRUB_NICE`] and friends). A host that has not run `setup --upgrade` since
/// the priority change still has the idle-class unit, and a drop-in under
/// `das-scrub.service.d/` can lower it again; either differs here. systemd
/// answers `show` for a unit it has no file for, with its defaults and exit 0,
/// so a unit that is not `loaded` is reported as such before any value is
/// compared. A probe that failed or printed no such property is reported,
/// never read as "fine".
fn scrub_priority_report(shown: Result<String, String>) -> Vec<CheckLine> {
    let shown = match shown {
        Ok(s) => s,
        Err(e) => {
            return vec![CheckLine::warn(format!(
                "das-scrub.service priority could not be read back: {e}"
            ))];
        }
    };
    let value = |key: &str| {
        shown
            .lines()
            .find_map(|l| l.trim().strip_prefix(key).and_then(|r| r.strip_prefix('=')))
            .map(str::trim)
    };
    let show = |v: Option<&str>| v.unwrap_or("(not reported)").to_string();
    let load = value("LoadState");
    if load != Some("loaded") {
        // Masked is how an operator stops a unit on purpose (a supervisor
        // restarts a merely stopped one), so it is not told to reinstall it.
        let hint = if load == Some("masked") {
            "  Masked on purpose? When the stop is over: systemctl unmask das-scrub.service"
        } else {
            "  Install das-scrub.service: sudo btrdasd setup --upgrade (between runs)"
        };
        return vec![
            CheckLine::fail(format!(
                "das-scrub.service is not loaded (LoadState={})",
                show(load)
            )),
            CheckLine::more(hint),
        ];
    }
    let nice = value("Nice");
    let class = value("IOSchedulingClass");
    let level = value("IOSchedulingPriority");
    // systemd prints the class as its number (2) on current versions and as
    // its name on others; both mean best-effort.
    let class_ok = matches!(class, Some(c) if c == SCRUB_IO_CLASS || c == "2");
    if nice == Some(SCRUB_NICE) && class_ok && level == Some(SCRUB_IO_LEVEL) {
        return vec![CheckLine::ok(format!(
            "das-scrub.service runs at nice {SCRUB_NICE}, {SCRUB_IO_CLASS} I/O level {SCRUB_IO_LEVEL}"
        ))];
    }
    vec![
        CheckLine::fail(format!(
            "das-scrub.service priority DIFFERS from what setup writes: Nice={} IOSchedulingClass={} \
             IOSchedulingPriority={} (expected Nice={SCRUB_NICE} IOSchedulingClass={SCRUB_IO_CLASS} \
             IOSchedulingPriority={SCRUB_IO_LEVEL})",
            show(nice),
            show(class),
            show(level)
        )),
        CheckLine::more(
            "  A stale unit: sudo btrdasd setup --upgrade (between runs). A drop-in: \
             systemctl cat das-scrub.service",
        ),
    ]
}

/// The lines `setup --check` prints about udisks visibility, given the result
/// of reading udev's database. A database that could not be read is reported
/// as not checked — it must never read as "nothing exposed".
pub fn udisks_report(export_db: Result<String, String>, config: &Config) -> Vec<CheckLine> {
    let db = match export_db {
        Ok(db) => db,
        Err(e) => {
            return vec![CheckLine::warn(format!(
                "udisks visibility NOT checked: {e}"
            ))];
        }
    };
    let mut lines = Vec::new();
    for t in udisks_exposure(&db, config) {
        match t.verdict() {
            ExposureVerdict::Hidden => lines.push(CheckLine::ok(format!(
                "Target {} hidden from udisks ({})",
                t.label,
                t.hidden.join(", ")
            ))),
            ExposureVerdict::Exposed => {
                lines.push(CheckLine::fail(format!(
                    "Target {} EXPOSED to udisks — a desktop login can automount {}",
                    t.label,
                    t.exposed.join(", ")
                )));
                lines.push(CheckLine::more("  Fix with: sudo btrdasd setup --upgrade"));
            }
            ExposureVerdict::NotAttached => lines.push(CheckLine::warn(format!(
                "Target {} not attached — udisks visibility could not be checked",
                t.label
            ))),
        }
    }
    lines
}

/// The lines `setup --check` prints about the RECOVERY partition name on each
/// configured recovery ESP, read from udev's database (bd
/// `DAS-Backup-Manager-eg4j.18`). An ESP without that name can be mounted
/// read-write as root by fwupd. An ESP not attached is a valid state (an absent
/// recovery drive), never a failure; a database that could not be read is
/// reported as not checked, never as fine.
pub fn recovery_esp_name_report(
    export_db: &Result<String, String>,
    config: &Config,
) -> Vec<CheckLine> {
    let mut lines = Vec::new();
    for target in &config.targets {
        let Some(raw) = target.esp_partuuid.as_deref() else {
            continue;
        };
        if !buttered_dasd::config::is_partuuid(raw) {
            lines.push(CheckLine::warn(format!(
                "Target {}: esp_partuuid {raw:?} is not a PARTUUID — no RECOVERY name rule \
                 was written for it, so fwupd may mount that ESP",
                target.label
            )));
            continue;
        }
        let wanted = raw.to_ascii_lowercase();
        let db = match export_db {
            Ok(db) => db,
            Err(e) => {
                lines.push(CheckLine::warn(format!(
                    "Target {} ESP RECOVERY name NOT checked: {e}",
                    target.label
                )));
                continue;
            }
        };
        let mut named = Vec::new();
        let mut unnamed = Vec::new();
        for record in db.split("\n\n") {
            let prop = |key: &str| {
                record
                    .lines()
                    .filter_map(|l| l.strip_prefix("E: "))
                    .find_map(|kv| kv.strip_prefix(key).and_then(|v| v.strip_prefix('=')))
            };
            if prop("SUBSYSTEM") != Some("block")
                || !prop("ID_PART_ENTRY_UUID").is_some_and(|u| u.eq_ignore_ascii_case(&wanted))
            {
                continue;
            }
            let dev = prop("DEVNAME").unwrap_or("(unnamed device)").to_string();
            if prop("ID_PART_ENTRY_NAME") == Some("RECOVERY") {
                named.push(dev);
            } else {
                unnamed.push(dev);
            }
        }
        if !unnamed.is_empty() {
            lines.push(CheckLine::fail(format!(
                "Target {} ESP {} is not named RECOVERY in udev — fwupd may mount it read-write",
                target.label,
                unnamed.join(", ")
            )));
            lines.push(CheckLine::more(
                "  Fix with: sudo btrdasd setup --upgrade, or: sudo udevadm trigger \
                 --action=change --subsystem-match=block \
                 --property-match=ID_PART_ENTRY_UUID=<its PARTUUID>",
            ));
        } else if !named.is_empty() {
            lines.push(CheckLine::ok(format!(
                "Target {} ESP named RECOVERY in udev, so fwupd skips it ({})",
                target.label,
                named.join(", ")
            )));
        } else {
            lines.push(CheckLine::ok(format!(
                "Target {} ESP not attached — its RECOVERY name could not be checked",
                target.label
            )));
        }
    }
    lines
}

/// Install using system defaults (/etc, /). `_held`: the caller holds
/// setup's locks ([`SetupLocks`]) — this replaces the scripts and `btrbk.conf`
/// a running backup uses.
pub fn install(config: &Config, _held: &SetupLocks) -> Result<(), Box<dyn std::error::Error>> {
    install_to_prefix(
        config,
        Path::new("/"),
        Path::new(CONFIG_FILE),
        Path::new(MANIFEST_FILE),
    )?;
    apply_udev_rules(config);
    // Only in real installs — `install_to_prefix` never touches the host's units.
    let units_dir = buttered_dasd::unit_links::units_dir(Path::new(CONFIG_FILE))?;
    install_schedule(
        config,
        &buttered_dasd::unit_links::UnitDirs {
            systemd: Path::new(buttered_dasd::unit_links::SYSTEMD_DIR),
            units: &units_dir,
        },
        &|args| command_status(SYSTEMCTL, args),
    )
}

/// The units setup writes, each service before its timer.
const SETUP_UNITS: [&str; 8] = [
    "das-backup.service",
    "das-backup.timer",
    "das-backup-full.service",
    "das-backup-full.timer",
    "das-scrub.service",
    "das-scrub.timer",
    "das-backup-doctor.service",
    "das-backup-doctor.timer",
];

/// The `systemctl` invocations that put the schedule in place for `config`, in
/// the order they must run. Empty on any init system but systemd: there the
/// schedule is the generated cron entry, and there is no unit to enable.
fn schedule_unit_operations(config: &Config) -> Vec<Vec<&'static str>> {
    if config.init.system == crate::setup::config::InitSystem::Systemd {
        // das-scrub.service/.timer are always generated and installed (see
        // GeneratedFiles::generate), but the timer is only *enabled* when
        // `[scrub].enabled = true`. The scrub engine itself ignores
        // `enabled` for manual `btrdasd scrub run` invocations (warn only)
        // — the timer is the sole enforcement point for the schedule
        // (bd DAS-Backup-Manager-atq). Explicitly disable on the false path
        // too (not just "skip enabling") so a later `enabled = true -> false`
        // edit followed by `setup --upgrade` actually turns the timer off:
        // that is `install_schedule`'s last step, not an entry here, because
        // a linked unit is never given `disable --now`
        // (bd DAS-Backup-Manager-5237.7, `unit_links::keep_disabled`).

        // das-backup-doctor.timer is always generated and always enabled —
        // unlike das-scrub, there is no `[doctor].enabled` config toggle
        // (bd DAS-Backup-Manager-01u). Rationale: the drift check is a fast,
        // read-mostly scan (mount + `btrfs subvolume list` + compare), not a
        // resource-intensive operation like a multi-hour scrub pass, so there
        // is no meaningful cost an operator would want to opt out of — and a
        // drift detector that's off by default defeats its own purpose (the
        // whole feature exists because the 2026-05-17 audit found ~30
        // subvolumes silently unbacked-up for months; an opt-in check would
        // have caught none of them any sooner than a human remembering to
        // look). If a future need for disabling it emerges, add
        // `[doctor].enabled` and gate this the same way scrub is gated above.
        let mut ops = vec![
            vec!["daemon-reload"],
            vec!["enable", "--now", "das-backup.timer"],
            vec!["enable", "--now", "das-backup-full.timer"],
        ];
        if config.scrub.enabled {
            ops.push(vec!["enable", "--now", "das-scrub.timer"]);
        }
        ops.push(vec!["enable", "--now", "das-backup-doctor.timer"]);
        ops
    } else {
        Vec::new()
    }
}

/// Enable (or, for a disabled scrub, disable) the timers `config` calls for.
///
/// Every operation is attempted even after one fails, and the failures are
/// collected rather than discarded — see `command_status`.
fn install_schedule(
    config: &Config,
    unit_dirs: &buttered_dasd::unit_links::UnitDirs<'_>,
    systemctl: UnitRunner,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut unit_errors: Vec<String> = schedule_unit_operations(config)
        .iter()
        .filter_map(|op| systemctl(op).err())
        .collect();
    // A scrub timer switched off in the config: stopped, disabled and linked
    // again, so the unit stays for a manual run (bd DAS-Backup-Manager-atq,
    // DAS-Backup-Manager-5237.7).
    if config.init.system == crate::setup::config::InitSystem::Systemd
        && !config.scrub.enabled
        && let Err(e) =
            buttered_dasd::unit_links::keep_disabled(unit_dirs, "das-scrub.timer", systemctl)
    {
        unit_errors.push(e);
    }

    // A schedule that was not installed is not an install that succeeded.
    // This is the entire point of finding #5: the command's purpose is to
    // put the timers in place, so failing to do so must not be reported as
    // success. Listed individually because "one timer failed" and "systemd
    // is unreachable" need different operator responses.
    if !unit_errors.is_empty() {
        for e in &unit_errors {
            eprintln!("ERROR: {e}");
        }
        return Err(format!(
            "{} systemd unit operation(s) failed — the backup schedule is NOT fully installed",
            unit_errors.len()
        )
        .into());
    }

    Ok(())
}

/// The unit name of a generated file that is a systemd unit: one directly
/// in systemd's own directory, as the templates name it.
fn systemd_unit_name(generated_path: &str) -> Option<&str> {
    generated_path
        .strip_prefix(buttered_dasd::unit_links::SYSTEMD_DIR)?
        .strip_prefix('/')
        .filter(|name| !name.is_empty() && !name.contains('/'))
}

/// Install with a custom root prefix — the core of [`install`], which runs it
/// on `/` under setup's locks; tests run it on a scratch tree. Private, so
/// nothing outside this module writes the installed files without the proof
/// of the locks.
fn install_to_prefix(
    config: &Config,
    root: &Path,
    config_path: &Path,
    manifest_path: &Path,
) -> Result<(), Box<dyn std::error::Error>> {
    // Generate all files first: a config the renderer refuses (bd xtnq) must
    // leave config.toml and every installed file as they are.
    let generated = GeneratedFiles::generate(config)?;

    // The systemd units go into a directory of their own, each linked from
    // systemd's (bd DAS-Backup-Manager-5237.7). One that cannot be placed —
    // a masked unit is a link to /dev/null, which a write would go through
    // — refuses the install here, before config.toml or any file is written.
    let units_dir = buttered_dasd::unit_links::units_dir(config_path)?;
    let systemd_dir = under_root(root, buttered_dasd::unit_links::SYSTEMD_DIR);
    let unit_dirs = buttered_dasd::unit_links::UnitDirs {
        systemd: &systemd_dir,
        units: &units_dir,
    };
    for (rel_path, _) in &generated.files {
        if let Some(unit) = systemd_unit_name(rel_path) {
            buttered_dasd::unit_links::placeable(&unit_dirs, unit)?;
        }
    }

    // Save config
    config.save(config_path)?;

    // What the PREVIOUS install put on disk. Needed to spot files that have
    // dropped out of the generated set (bd DAS-Backup-Manager-e23).
    let previous: Vec<String> = std::fs::read_to_string(manifest_path)
        .map(|t| {
            t.lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();

    // mtime of the running binary, for the staleness check below.
    let exe_mtime = std::env::current_exe()
        .ok()
        .and_then(|p| std::fs::metadata(p).ok())
        .and_then(|m| m.modified().ok());

    let mut manifest_entries = vec![config_path.to_string_lossy().to_string()];
    let mut skipped_newer: Vec<String> = Vec::new();

    for (rel_path, content) in &generated.files {
        // A unit: its file in the units directory, systemd's name the link
        // to it. Both are in the manifest: the link so that the stale-file
        // pass below, which removes what an older manifest lists and this
        // one lacks, never takes systemd's name for a unit away.
        if let Some(unit) = systemd_unit_name(rel_path) {
            buttered_dasd::unit_links::place(&unit_dirs, unit, content, None)?;
            for path in [unit_dirs.file(unit), unit_dirs.link(unit)] {
                manifest_entries.push(path.to_string_lossy().into_owned());
            }
            continue;
        }
        let full_path = if rel_path.starts_with('/') {
            root.join(rel_path.strip_prefix('/').unwrap_or(rel_path.as_ref()))
        } else {
            root.join(rel_path)
        };

        if let Some(parent) = full_path.parent() {
            std::fs::create_dir_all(parent)?;
        }

        // Never overwrite an on-disk SCRIPT that is NEWER than the binary carrying
        // the embedded copy (bd DAS-Backup-Manager-2lj). Scripts are compiled in
        // via include_str!, so a btrdasd built before a script edit holds a stale
        // copy; `setup --upgrade` would then silently downgrade the file that
        // `cmake --install` had just refreshed. Skipping is safe in the normal
        // direction too: after a rebuild the binary is newer than the file, so a
        // genuine upgrade still writes.
        //
        // The guard is scoped to the embedded scripts and MUST NOT be widened
        // (bd DAS-Backup-Manager-bwt). Config-derived files — btrbk.conf, the
        // systemd units, the cron entry — are rendered from `config.toml`, so a
        // binary older than the file says nothing about whether the file is
        // current. Applying the mtime test to them inverted its polarity: every
        // successful upgrade stamps them with `now`, so the next upgrade refused
        // to rewrite them, and it refused exactly when a real config change was
        // waiting to be applied — while still printing "Upgrade complete".
        let is_stale_overwrite = super::templates::is_embedded_script(rel_path)
            && match (exe_mtime, std::fs::metadata(&full_path)) {
                (Some(exe), Ok(meta)) => meta
                    .modified()
                    .ok()
                    .filter(|disk| *disk > exe)
                    .map(|_| {
                        std::fs::read(&full_path)
                            .map(|d| d != content.as_bytes())
                            .unwrap_or(false)
                    })
                    .unwrap_or(false),
                _ => false,
            };
        if is_stale_overwrite {
            skipped_newer.push(full_path.to_string_lossy().to_string());
            manifest_entries.push(full_path.to_string_lossy().to_string());
            continue;
        }

        // A new file renamed into place, never a rewrite of the old one: a
        // backup that has a script or btrbk.conf open keeps reading the old
        // file whole. Scripts are made executable; any other file keeps the
        // mode it had, as `write_atomic` keeps it for every caller.
        let mode = (full_path.extension().and_then(|e| e.to_str()) == Some("sh")).then_some(0o755);
        // Root-owned whatever owned the old file: each of these is run or
        // trusted by root (bd DAS-Backup-Manager-ztp).
        buttered_dasd::fsutil::write_atomic_root_owned(&full_path, content.as_bytes(), mode)?;

        manifest_entries.push(full_path.to_string_lossy().to_string());
    }

    // The helper's recovery-OS schedule units, written by an older version as
    // regular files in systemd's directory, move over (they are in no
    // manifest); the caller's daemon-reload follows.
    migrate_schedule_units(&unit_dirs);

    // No `after_index` entry: no state conf. One a sync wrote earlier, or an
    // earlier setup, must not outlive the entry that justified it.
    let state_conf = buttered_dasd::btrbk_conf::state_conf_path(config);
    if !generated
        .files
        .iter()
        .any(|(p, _)| Path::new(p) == state_conf)
    {
        buttered_dasd::btrbk_conf::write_or_remove(
            &root.join(state_conf.strip_prefix("/").unwrap_or(&state_conf)),
            None,
        )?;
    }

    // Write manifest
    if let Some(parent) = manifest_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    buttered_dasd::fsutil::write_atomic(manifest_path, &manifest_entries.join("\n"))?;

    // Create DB directory. Not fatal — `db_path` is absolute, so a prefixed
    // (packaging or test) install legitimately cannot create it — but never
    // silent either: `let _ =` here meant a read-only or full /var produced a
    // clean "Installation complete" and the first indexer run then died on
    // SQLITE_CANTOPEN with nothing in the install log to point at
    // (bd DAS-Backup-Manager-8wx).
    if let Err(e) = ensure_db_dir(&config.general.db_path) {
        eprintln!("Warning: {e}");
    }

    // Files the previous install owned that this one no longer generates. Left
    // behind they look installed and supported while nothing maintains them.
    let mut pruned = Vec::new();
    for stale in &previous {
        if manifest_entries.iter().any(|e| e == stale) {
            continue;
        }
        let path = Path::new(stale);
        // Only ever remove something the manifest says WE installed, and never
        // the config itself.
        // `exists()` follows a link: a unit's link whose file was removed a
        // line earlier reads as absent and would be left dangling (bd
        // DAS-Backup-Manager-5237.14). Only a link into the units directory
        // is ours to remove when it leads nowhere.
        let our_link = std::fs::read_link(path).is_ok_and(|t| t.parent() == Some(unit_dirs.units));
        if path == config_path || !(path.exists() || our_link) {
            continue;
        }
        match std::fs::remove_file(path) {
            Ok(()) => pruned.push(stale.clone()),
            Err(e) => eprintln!("Warning: could not remove stale file {stale}: {e}"),
        }
    }

    for path in &skipped_newer {
        println!(
            "Kept existing {path} — it is newer than this btrdasd binary, whose \
             embedded copy would be a downgrade (rebuild and re-run to update it)"
        );
    }
    for path in &pruned {
        println!("Removed stale file no longer generated: {path}");
    }

    println!("Installation complete.");
    println!("Config: {}", config_path.display());
    println!(
        "Manifest: {} ({} files)",
        manifest_path.display(),
        manifest_entries.len()
    );
    Ok(())
}

/// Uninstall using system defaults. `_held`: the caller holds setup's locks
/// ([`SetupLocks`]) — this removes the scripts, `btrbk.conf` and, if asked,
/// the database a running backup uses.
pub fn uninstall(
    remove_db: bool,
    keep_config: bool,
    _held: &SetupLocks,
) -> Result<(), Box<dyn std::error::Error>> {
    uninstall_core(
        Path::new(CONFIG_FILE),
        Path::new(MANIFEST_FILE),
        remove_db,
        keep_config,
        Path::new(SCHEDULE_UNIT_DIR),
        &|args| command_status(SYSTEMCTL, args),
    )
}

/// Where the helper writes the recovery-OS schedule units.
const SCHEDULE_UNIT_DIR: &str = buttered_dasd::recovery_os::panel::UNIT_DIR;

/// `uninstall` against an explicit config, manifest and systemd unit
/// directory (for testing); the units directory comes from the config's path.
fn uninstall_with(
    config_path: &Path,
    manifest_path: &Path,
    remove_db: bool,
    systemd_dir: &Path,
    systemctl: UnitRunner,
) -> Result<(), Box<dyn std::error::Error>> {
    uninstall_core(
        config_path,
        manifest_path,
        remove_db,
        false,
        systemd_dir,
        systemctl,
    )
}

/// `uninstall_with`, optionally leaving `config_path` where it is (`--keep-config`,
/// what a package's removal hook asks for: removing a package is not purging the
/// operator's configuration). Everything else the manifest lists goes as ever.
fn uninstall_core(
    config_path: &Path,
    manifest_path: &Path,
    remove_db: bool,
    keep_config: bool,
    systemd_dir: &Path,
    systemctl: UnitRunner,
) -> Result<(), Box<dyn std::error::Error>> {
    if !manifest_path.exists() {
        eprintln!(
            "No manifest found at {}. Nothing to uninstall.",
            manifest_path.display()
        );
        return Ok(());
    }

    // A config that will not load means the DB location is unknown. Saying so
    // matters when `--remove-db` was asked for: it used to be `.ok()`, so the
    // request was silently dropped and the operator was told "Uninstall
    // complete" with the database still on disk (bd DAS-Backup-Manager-8wx).
    let db_path = match Config::load(config_path) {
        Ok(c) => Some(c.general.db_path),
        Err(e) => {
            eprintln!(
                "Warning: could not read {} ({e}) — the database location is \
                 unknown and it will NOT be removed",
                config_path.display()
            );
            None
        }
    };

    // A timer left enabled after an uninstall keeps firing at 03:00 against
    // files that are no longer there. Each is stopped first and the eight
    // units disabled with no reload: `disable --now` unlinks a linked unit
    // while it is active, which leaves it failed (bd DAS-Backup-Manager-5237.7).
    for w in buttered_dasd::unit_links::retire(&SETUP_UNITS, systemctl) {
        eprintln!("Warning: {w}");
    }
    match buttered_dasd::unit_links::units_dir(config_path) {
        Ok(units) => {
            let dirs = buttered_dasd::unit_links::UnitDirs {
                systemd: systemd_dir,
                units: &units,
            };
            for w in remove_schedule_units(&dirs, systemctl) {
                eprintln!("Warning: {w}");
            }
        }
        Err(e) => eprintln!("Warning: {e} — recovery-OS schedule units, if any, are LEFT BEHIND"),
    }

    let (removed, problems) =
        uninstall_from_manifest_except(manifest_path, keep_config.then_some(config_path));
    println!("Removed {} files.", removed);
    if keep_config {
        println!("Kept {}.", config_path.display());
    }
    for p in &problems {
        eprintln!("Warning: {p}");
    }

    if let Err(e) = std::fs::remove_file(manifest_path) {
        eprintln!(
            "Warning: could not remove manifest {}: {e}",
            manifest_path.display()
        );
    }
    // Bare `remove_dir`: deliberately best-effort, because "the directory still
    // has operator files in it" is the normal outcome, not a fault.
    if let Some(config_dir) = config_path.parent() {
        let _ = std::fs::remove_dir(config_dir);
    }
    // The units directory, once the manifest's files are out of it.
    if let Ok(units_dir) = buttered_dasd::unit_links::units_dir(config_path) {
        let _ = std::fs::remove_dir(units_dir);
    }

    if remove_db
        && let Some(db) = db_path
        && Path::new(&db).exists()
    {
        std::fs::remove_file(&db)?;
        println!("Removed database: {}", db);
    }

    if let Err(e) = systemctl(&["daemon-reload"]) {
        eprintln!("Warning: {e}");
    }

    println!("Uninstall complete.");
    Ok(())
}

/// The names of the recovery-OS schedule units (`das-recovery-os-update-*`
/// `.service` and `.timer`) standing in `dir`, sorted. Where `dir` is
/// missing there are none; one that cannot be listed is a warning, the units
/// there left behind.
fn schedule_unit_names_in(
    dir: &Path,
    found: &mut std::collections::BTreeSet<String>,
) -> Vec<String> {
    use buttered_dasd::recovery_os::panel::UNIT_PREFIX;
    let mut warnings = Vec::new();
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return warnings,
        Err(e) => {
            warnings.push(format!(
                "could not list {} ({e}) — recovery-OS schedule units there, if any, are LEFT BEHIND",
                dir.display()
            ));
            return warnings;
        }
    };
    for entry in entries {
        match entry {
            Ok(e) => {
                let name = e.file_name().to_string_lossy().into_owned();
                if name.starts_with(UNIT_PREFIX)
                    && (name.ends_with(".timer") || name.ends_with(".service"))
                {
                    found.insert(name);
                }
            }
            Err(e) => warnings.push(format!(
                "could not read an entry of {} ({e}) — a recovery-OS schedule unit may be LEFT BEHIND",
                dir.display()
            )),
        }
    }
    warnings
}

/// Remove the recovery-OS schedule units the helper wrote
/// (`das-recovery-os-update-*.{service,timer}`; they are in no manifest),
/// found in the units directory and in systemd's own, whichever layout they
/// are in: each timer stopped, all disabled in one call without a reload
/// ([`buttered_dasd::unit_links::retire`]), then each unit's files removed. A schedule left
/// behind would start a VM session from a script that is gone. A unit whose
/// name at systemd's is a link that is not its own (a masked one) is left
/// alone and said so. Every failure is a warning, returned (without its
/// `Warning: ` prefix) for the caller to print, as for the other units; the
/// caller's daemon-reload follows.
fn remove_schedule_units(
    dirs: &buttered_dasd::unit_links::UnitDirs<'_>,
    systemctl: UnitRunner,
) -> Vec<String> {
    let mut found = std::collections::BTreeSet::new();
    let mut warnings = schedule_unit_names_in(dirs.units, &mut found);
    warnings.extend(schedule_unit_names_in(dirs.systemd, &mut found));
    let mut ours: Vec<&str> = Vec::new();
    for name in &found {
        match buttered_dasd::unit_links::slot(dirs, name) {
            Ok(_) => ours.push(name),
            Err(e) => warnings.push(format!("{name} left in place: {e}")),
        }
    }
    warnings.extend(buttered_dasd::unit_links::retire(&ours, systemctl));
    for name in ours {
        match buttered_dasd::unit_links::remove_files(dirs, name) {
            Ok(()) => println!("Removed schedule unit: {}", dirs.link(name).display()),
            Err(e) => warnings.push(e),
        }
    }
    warnings
}

/// A recovery-OS schedule unit an older version left as a regular file in
/// systemd's directory becomes the link to a file of the same text in the
/// units directory, services before timers, so the helper's units are laid
/// out like setup's own. Not in the manifest. One that cannot be moved —
/// unreadable, or a name another project holds — is a warning and stays as it
/// is. The caller reloads systemd.
fn migrate_schedule_units(dirs: &buttered_dasd::unit_links::UnitDirs<'_>) {
    let mut found = std::collections::BTreeSet::new();
    for w in schedule_unit_names_in(dirs.systemd, &mut found) {
        eprintln!("Warning: {w}");
    }
    let mut regular: Vec<&String> = found
        .iter()
        .filter(|n| {
            matches!(
                buttered_dasd::unit_links::slot(dirs, n),
                Ok(buttered_dasd::unit_links::Slot::Regular)
            )
        })
        .collect();
    regular.sort_by_key(|n| (n.ends_with(".timer"), n.as_str()));
    for name in regular {
        let moved = std::fs::read_to_string(dirs.link(name))
            .map_err(|e| format!("cannot read {}: {e}", dirs.link(name).display()))
            .and_then(|text| buttered_dasd::unit_links::place(dirs, name, &text, None));
        match moved {
            Ok(()) => println!("Moved schedule unit into {}: {name}", dirs.units.display()),
            Err(e) => eprintln!("Warning: schedule unit {name} left as it is: {e}"),
        }
    }
}

/// Create the parent directory of `db_path`, describing the failure instead of
/// discarding it.
fn ensure_db_dir(db_path: &str) -> Result<(), String> {
    let Some(parent) = Path::new(db_path).parent() else {
        return Err(format!("database path '{db_path}' has no parent directory"));
    };
    std::fs::create_dir_all(parent).map_err(|e| {
        format!(
            "could not create database directory {}: {e} — the indexer will fail to open {db_path}",
            parent.display()
        )
    })
}

/// Remove all files listed in a manifest.
///
/// Returns `(files removed, problems)`. The problems are the point: this used
/// to return a bare count, an unreadable manifest returned `0`, and every
/// `remove_file` error was dropped by `.is_ok()` — so an uninstall that removed
/// nothing, or that left half the tree behind on a read-only `/usr`, printed
/// "Removed 0 files." and "Uninstall complete." and looked identical to one
/// that had nothing left to do (bd DAS-Backup-Manager-8wx). Private, like
/// [`install_to_prefix`]: the removal happens only under setup's locks.
#[cfg(test)]
fn uninstall_from_manifest(manifest_path: &Path) -> (usize, Vec<String>) {
    uninstall_from_manifest_except(manifest_path, None)
}

/// `uninstall_from_manifest`, skipping the entry equal to `keep`.
fn uninstall_from_manifest_except(
    manifest_path: &Path,
    keep: Option<&Path>,
) -> (usize, Vec<String>) {
    let mut problems: Vec<String> = Vec::new();
    let content = match std::fs::read_to_string(manifest_path) {
        Ok(c) => c,
        Err(e) => {
            problems.push(format!(
                "could not read manifest {}: {e} — NOTHING was removed",
                manifest_path.display()
            ));
            return (0, problems);
        }
    };

    let mut removed = 0;
    // The state conf sits beside every listed btrbk.conf; a sync may have
    // written it after the manifest was, so it is named from the sibling.
    let siblings: Vec<PathBuf> = content
        .lines()
        .map(|l| Path::new(l.trim()))
        .filter(|p| p.file_name().is_some_and(|n| n == "btrbk.conf"))
        .map(|p| p.with_file_name("btrbk-state.conf"))
        .collect();
    for path in content
        .lines()
        .map(|l| PathBuf::from(l.trim()))
        .chain(siblings)
    {
        if keep.is_some_and(|k| k == path) {
            continue;
        }
        // Not `exists()`: that follows a link, and a unit's link whose file
        // went a line earlier would be passed over and left dangling.
        if std::fs::symlink_metadata(&path).is_err() {
            continue;
        }
        match std::fs::remove_file(&path) {
            Ok(()) => removed += 1,
            Err(e) => problems.push(format!("could not remove {}: {e}", path.display())),
        }
    }
    (removed, problems)
}

/// Can we open a TCP connection to the configured mail relay?
///
/// Used only to warn during `--upgrade`/`--check`. A connect is the whole test:
/// it proves something is listening, which is the failure this catches (relay
/// not installed, not running, or a config pointing at the wrong port). It
/// deliberately does not speak SMTP — a real send is the only proof of
/// deliverability, and that belongs to a backup run, not the installer.
fn relay_reachable(config: &Config) -> bool {
    let addr = format!("{}:{}", config.email.smtp_host, config.email.smtp_port);
    let Ok(mut addrs) = addr.to_socket_addrs() else {
        return false;
    };
    addrs.any(|sa| TcpStream::connect_timeout(&sa, Duration::from_secs(2)).is_ok())
}

/// Rewrite settings that a new binary would otherwise misread from an
/// old-but-valid `config.toml`.
///
/// The live config is preserved across upgrades, and every save edits it in
/// place (bd DAS-Backup-Manager-28il). A key the file leaves out takes the
/// running binary's compiled default, so a default change reaches an existing
/// host for such a key — except the keys that decide what is backed up, where
/// and for how long (`splice::PINNED` in `config.rs`, and each subvolume
/// entry's snapshot name): every save writes those out with their current
/// values. A default change to one of them therefore reaches only a file no
/// pinning version (this one or later) has saved yet — a fresh install, or a
/// host whose config.toml was last written by an older version, until its
/// first save by this one. Any setting whose *meaning* changes between
/// releases has to be migrated here or the upgraded host silently keeps the
/// old behaviour.
///
/// Returns the human-readable list of changes applied (empty when nothing
/// needed changing). Idempotent: running it twice changes nothing the second
/// time, which is what makes it safe on every `--upgrade`.
fn migrate_config(config: &mut Config) -> Vec<String> {
    let mut changes = Vec::new();

    // 2026-08-06 — Protonmail Bridge to local mail relay.
    //
    // Port 1025 is Bridge's loopback submission port. A host still carrying it
    // would have the new, credential-free sender talking to Bridge, which
    // demands authentication — so every report would fail rather than fail
    // over. Only the exact Bridge port is rewritten: an operator who has
    // deliberately set some other port keeps it.
    if config.email.smtp_port == 1025 {
        config.email.smtp_port = 25;
        changes.push(
            "[email] smtp_port 1025 -> 25 (Protonmail Bridge -> local mail relay)".to_string(),
        );
    }

    changes
}

/// `--upgrade` on the host: reload the existing config, apply migrations,
/// remove the backup units older versions installed under `/usr`, regenerate
/// every file and restart the D-Bus helper onto the binary just installed —
/// all of it under setup's three locks at `site` ([`SetupLocks`]) — the helper's
/// unit reached through the real `systemctl`. A refusal is said on `warn`;
/// everything else on `say`.
pub fn upgrade(
    site: &SetupLockSite,
    config_path: &Path,
    say: &mut dyn FnMut(String),
    warn: &mut dyn FnMut(String),
) -> Result<SetupOutcome, Box<dyn std::error::Error>> {
    let active_state = || {
        command_stdout(
            SYSTEMCTL,
            &["show", "--property=ActiveState", "--value", HELPER_UNIT],
        )
    };
    let refuses_manual_stop = || {
        command_stdout(
            SYSTEMCTL,
            &[
                "show",
                "--property=RefuseManualStop",
                "--value",
                HELPER_UNIT,
            ],
        )
    };
    let unit_timeout = |property: &str| {
        command_stdout(
            SYSTEMCTL,
            &[
                "show",
                &format!("--property={property}"),
                "--value",
                HELPER_UNIT,
            ],
        )
        .unwrap_or_default()
    };
    let systemctl = |args: &[&str]| {
        let limit = helper_restart_limit(
            &unit_timeout("TimeoutStopUSec"),
            &unit_timeout("TimeoutStartUSec"),
        );
        command_status_within(SYSTEMCTL, args, limit)
    };
    let retire = |say: &mut dyn FnMut(String)| {
        super::retired_units::remove_retired_units(Path::new(RETIRE_ROOT), say)
    };
    upgrade_with(
        site,
        config_path,
        &UpgradeHost {
            relay_up: &relay_reachable,
            retire: &retire,
            install: &install,
            helper: HelperHost {
                active_state: &active_state,
                refuses_manual_stop: &refuses_manual_stop,
                systemctl: &systemctl,
            },
        },
        say,
        warn,
    )
}

/// Leave with `code`, once everything said has reached stdout.
pub fn exit_with(code: i32) -> ! {
    use std::io::Write;
    // Best effort: every line was already written by println!.
    let _ = std::io::stdout().flush();
    std::process::exit(code)
}

/// `setup --upgrade`'s exit status when the files were upgraded but the
/// helper is the operator's to restart: the init system is not systemd, so
/// this tool can neither tell whether one runs nor restart it. A helper left
/// running keeps the binary it started with — one that cannot read a run with
/// unknown counts — so it is not success.
pub const UPGRADE_RESTART_DEFERRED_EXIT: i32 = 3;

/// `btrdasd setup`'s exit status when a backup, a scrub pass, or a job holding the DAS
/// maintenance lock, was running — or, for `--modify`, when `config.toml`
/// changed while the wizard was open: nothing was written or removed — try
/// again later. `EX_TEMPFAIL`, as `walk` and `restore --no-wait` exit when
/// they find that lock held.
pub const SETUP_REFUSED_EXIT: i32 = buttered_dasd::maintenance::DEFERRED_EXIT_CODE;

/// How a `btrdasd setup` mode ended, when it did not fail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetupOutcome {
    /// Done: the files written or removed — for `--upgrade`, the helper
    /// restarted or not running — or, for `--check`, the check made.
    Done,
    /// `--upgrade` regenerated the files; the helper is the operator's to
    /// restart.
    RestartDeferred,
    /// Nothing written or removed: a job held one of setup's locks, or
    /// `config.toml` changed under `--modify`.
    Refused,
}

/// The exit status of a setup run that ended `outcome` — the one place a
/// refusal becomes [`SETUP_REFUSED_EXIT`], for every mode.
pub fn exit_status(outcome: SetupOutcome) -> i32 {
    match outcome {
        SetupOutcome::Done => 0,
        SetupOutcome::RestartDeferred => UPGRADE_RESTART_DEFERRED_EXIT,
        SetupOutcome::Refused => SETUP_REFUSED_EXIT,
    }
}

/// What `setup --upgrade` records as the maintenance lock's holder.
const UPGRADE_JOB: &str = "btrdasd setup --upgrade";

/// What `--upgrade` asks of the host, one seam per step: the host's own in
/// [`upgrade`], recorders and scratch trees in tests.
struct UpgradeHost<'a> {
    /// Whether the configured mail relay answers.
    relay_up: RelayProbe<'a>,
    /// Removes what older versions installed and this one no longer does.
    retire: Retirer<'a>,
    /// Regenerates every file.
    install: Installer<'a>,
    /// Reaches the D-Bus helper's unit.
    helper: HelperHost<'a>,
}

/// `upgrade` with setup's lock files at `site`, the config at `config_path`,
/// and the host as `host` binds it. Everything from the config's rewrite to the
/// helper's restart happens under the locks, which are let go before the last
/// line. Progress goes to `say`, one line per call; a refusal to `warn`.
fn upgrade_with(
    site: &SetupLockSite,
    config_path: &Path,
    host: &UpgradeHost,
    say: &mut dyn FnMut(String),
    warn: &mut dyn FnMut(String),
) -> Result<SetupOutcome, Box<dyn std::error::Error>> {
    let ran = under_setup_locks(site, UPGRADE_JOB, |held| {
        let Prepared { config, refused } = prepare_upgrade(config_path, host.relay_up, say)?;
        // The backup units an older `cmake --install` wrote under /usr
        // (bd DAS-Backup-Manager-7rf) go first, so the reload regenerating
        // ends with sees them gone. One that could not be removed fails the
        // upgrade, but only once everything else has been done. When
        // regenerating fails, or `[init].system` is not systemd, no reload
        // follows, and that is harmless: the copies removed here were shadowed
        // by setup's units of the same names in /etc/systemd/system, so nothing
        // systemd has loaded changes, and one it had loaded from a copy goes at
        // its next reload.
        let retired = (host.retire)(say);
        // Refused by the btrbk.conf renderer (bd xtnq): nothing was saved
        // and nothing is regenerated, but the helper is still restarted onto
        // the new binary, as below; the refusal is what fails the upgrade.
        if let Some(mut why) = refused {
            say("Not regenerating files: the configuration is refused.".to_string());
            let restarted = restart_helper(&config, &host.helper, held, say);
            if let Err(e) = retired {
                why.push_str(&format!("; and removing the old units failed: {e}"));
            }
            if let Err(e) = restarted {
                why.push_str(&format!("; and the helper restart failed: {e}"));
            }
            return Err(why.into());
        }
        say(format!(
            "Regenerating files from {}...",
            config_path.display()
        ));
        // The helper is restarted even when regenerating failed: what it runs
        // is the binary `cmake --install` or the package already put in place,
        // not anything written here, and left alone it keeps the old one.
        let installed = (host.install)(&config, held);
        let restarted = restart_helper(&config, &host.helper, held, say);
        installed?;
        retired?;
        Ok(restarted?)
    })?;
    let restarted = match ran {
        Locked::Ran(restarted) => restarted,
        Locked::Refused(why) => {
            warn(why);
            return Ok(SetupOutcome::Refused);
        }
    };
    Ok(match restarted {
        HelperRestart::Done => {
            say("Upgrade complete.".to_string());
            SetupOutcome::Done
        }
        HelperRestart::Deferred => {
            say(format!(
                "Files upgraded; the {HELPER_UNIT} restart is deferred (exit \
                 {UPGRADE_RESTART_DEFERRED_EXIT})."
            ));
            SetupOutcome::RestartDeferred
        }
    })
}

/// Where the three locks setup takes are: the host's in production, scratch
/// files in tests.
pub struct SetupLockSite {
    /// The backup singleton — `/run/das-backup.lock`.
    pub backup: PathBuf,
    /// The scrub singleton — `/run/das-scrub.lock`, held by a scrub pass for
    /// the whole of its life.
    pub scrub: PathBuf,
    /// The DAS maintenance lock — `/run/das-maintenance.lock`.
    pub maintenance: PathBuf,
}

impl SetupLockSite {
    /// The host's: the files `backup-run.sh`, `btrdasd backup`, the scrub
    /// engine and every job that mounts a backup target take.
    pub fn production() -> Self {
        Self {
            backup: PathBuf::from(buttered_dasd::backup::BACKUP_LOCK_PATH),
            scrub: PathBuf::from(buttered_dasd::scrub::SCRUB_LOCK_PATH),
            maintenance: PathBuf::from(buttered_dasd::scrub::MAINTENANCE_LOCK_PATH),
        }
    }
}

/// Proof that this process holds the backup singleton, the scrub singleton and
/// the DAS maintenance lock, for as long as the value lives. [`take_setup_locks`] is
/// the only way to get one, and everything setup does to the installed files
/// needs one — `install`, `uninstall`, `uninstall_all` and the helper restart
/// take it as an argument — so a mode that skips the locks does not compile.
///
/// Why these (`.claude/rules/backup.md` §Never Run `setup --upgrade` …): setup's
/// writes are atomic — a new file renamed into place, so a backup already
/// reading `backup-run.sh` keeps reading the old one whole — but a run must
/// still see one version of the files from its start to its end: the scripts
/// it calls later, the `btrbk.conf` btrbk reads, the config sync reads again.
/// And an uninstall removes them. A backup holds the singleton from its start,
/// also while it still waits for the maintenance lock. The maintenance lock is
/// held by every job that mounts a backup target, and none of them may be
/// mounting while the helper restart kills the helper's jobs. The scrub
/// singleton, because a scrub pass holds it for its whole life but the
/// maintenance lock only while it scrubs: a pass waiting for that lock (or,
/// bd DAS-Backup-Manager-su1b.2, yielded to a backup) would otherwise go on
/// with files setup replaced or removed under it.
pub struct SetupLocks {
    // Dropped in declaration order: the maintenance lock — its record emptied
    // first — then the scrub singleton, then the backup singleton, the
    // reverse of taking them.
    _maintenance: MaintenanceHeld,
    _scrub: buttered_dasd::backup::SingletonHeld,
    _backup: buttered_dasd::backup::SingletonHeld,
}

/// How setup found its three locks.
enum SetupLockAttempt {
    /// All taken, and held until the value is dropped.
    Taken(SetupLocks),
    /// Another holds one of them: what setup says, naming it. Nothing is held.
    Busy(String),
}

/// Take setup's three locks without waiting, in the project's order — the
/// backup singleton, the scrub singleton, then the maintenance lock,
/// recording `job` as its holder — or say which one is held, and by whom,
/// holding none. Not waiting is the point: setup is run by hand, and a backup
/// or a scrub pass can run for hours. A lock file that cannot be opened is an
/// error, never a free lock.
fn take_setup_locks(site: &SetupLockSite, job: &str) -> Result<SetupLockAttempt, String> {
    // `job` (`btrdasd setup --upgrade`) is recorded in the singleton too:
    // `backup-run.sh` reads it and waits for setup instead of skipping its run
    // (bd DAS-Backup-Manager-al9) — jobs here start with "btrdasd setup".
    let Some(backup) = buttered_dasd::backup::SingletonHeld::try_acquire_at(&site.backup, job)
        .map_err(|e| e.to_string())?
    else {
        return Ok(SetupLockAttempt::Busy(backup_held_line(&site.backup)));
    };
    // On every early return below, what was taken is let go as this returns,
    // each record emptied first. `job` is recorded in the scrub singleton
    // too: a scrub pass reads it and waits for setup instead of skipping its
    // month, and `scrub cancel` does not take it for a pass (bd
    // DAS-Backup-Manager-su1b.2).
    let Some(scrub) = buttered_dasd::backup::SingletonHeld::try_acquire_at(&site.scrub, job)
        .map_err(|e| e.to_string())?
    else {
        return Ok(SetupLockAttempt::Busy(scrub_pass_held_line(
            &site.scrub,
            &buttered_dasd::maintenance::holder_of(&site.scrub),
        )));
    };
    let Some(maintenance) =
        MaintenanceHeld::try_acquire_at(&site.maintenance, job).map_err(|e| e.to_string())?
    else {
        return Ok(SetupLockAttempt::Busy(maintenance_held_line(
            &site.maintenance,
            &buttered_dasd::maintenance::holder_of(&site.maintenance),
        )));
    };
    Ok(SetupLockAttempt::Taken(SetupLocks {
        _maintenance: maintenance,
        _scrub: scrub,
        _backup: backup,
    }))
}

/// What setup says, and stops at, when the backup singleton at `path` is held,
/// naming its holder as it recorded itself (bd DAS-Backup-Manager-al9): a
/// backup — `backup-run.sh`, or `btrdasd backup` from the CLI or the GUI,
/// which hold it from the start, while they wait for the DAS maintenance lock
/// too — another `btrdasd setup`, or a configuration edit.
fn backup_held_line(path: &Path) -> String {
    format!(
        "Refused, nothing written or removed: {} is held by {}, so a backup, another btrdasd \
         setup or a configuration edit is running. A running backup reads the scripts and \
         btrbk.conf that setup rewrites. Run setup again once it has finished (exit \
         {SETUP_REFUSED_EXIT}).",
        path.display(),
        buttered_dasd::maintenance::holder_of(path)
    )
}

/// What setup says, and stops at, when the scrub singleton at `path` is held:
/// a scrub pass is alive — scrubbing, or waiting for the DAS maintenance lock
/// without holding it (bd DAS-Backup-Manager-su1b.2) — naming `holder` as its
/// record does (`btrdasd scrub run pid N`; an older pass records nothing).
fn scrub_pass_held_line(path: &Path, holder: &str) -> String {
    format!(
        "Refused, nothing written or removed: the scrub singleton {} is held by {holder}, so a \
         scrub pass is running, scrubbing or waiting for the DAS maintenance lock. A running \
         pass uses the files setup rewrites. Run setup again once it has finished (btrdasd \
         scrub status; exit {SETUP_REFUSED_EXIT}).",
        path.display()
    )
}

/// What setup says, and stops at, when the DAS maintenance lock at `path` is
/// held by `holder`, as its record names it.
fn maintenance_held_line(path: &Path, holder: &str) -> String {
    format!(
        "Refused, nothing written or removed: the DAS maintenance lock {} is held by {holder}. \
         Run setup again once that job has finished (exit {SETUP_REFUSED_EXIT}).",
        path.display()
    )
}

/// What became of a change setup wanted to make under its locks.
#[derive(Debug, PartialEq, Eq)]
pub enum Locked<T> {
    /// Both locks were taken, the change made — this is what it returned — and
    /// the locks let go again.
    Ran(T),
    /// A job holds one of them, as this says: the change was not made.
    Refused(String),
}

/// Run `change` — the part of a setup mode that writes or removes installed
/// files — holding setup's three locks from before its first write until it
/// returns, and let them go then, whether it succeeded or failed. While a job
/// holds any of them `change` is not run, and the result says which lock, and
/// by whom.
pub fn under_setup_locks<T>(
    site: &SetupLockSite,
    job: &str,
    change: impl FnOnce(&SetupLocks) -> Result<T, Box<dyn std::error::Error>>,
) -> Result<Locked<T>, Box<dyn std::error::Error>> {
    match take_setup_locks(site, job)? {
        SetupLockAttempt::Busy(why) => Ok(Locked::Refused(why)),
        // `held` is dropped as the arm ends: after `change`, on either path.
        SetupLockAttempt::Taken(held) => change(&held).map(Locked::Ran),
    }
}

/// How the helper step of an upgrade ended, when it did not fail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HelperRestart {
    /// Restarted onto the new binary, or not running at all.
    Done,
    /// Left for the operator, who was told so: the init system is not systemd.
    Deferred,
}

/// How long one `systemctl try-restart` may take, under setup's locks, before
/// it is reported as failed and the locks let go as the upgrade ends.
///
/// It must outlast systemd's own handling of the restart, or the maintenance
/// lock could be let go while the old helper — and a GUI job in it — is still
/// alive and could mount. systemd waits up to `TimeoutStopSec` for the old
/// helper to stop on SIGTERM, then sends SIGKILL and waits for the processes to
/// go, and gives the new one `TimeoutStartSec` to claim its bus name. The unit
/// sets neither, so they are the manager's defaults: 90 s each upstream, which
/// is 270 s even allowing a second stop timeout for the SIGKILL wait. An
/// override can set them longer, or `infinity`, so the bound is read from the
/// unit itself ([`helper_restart_limit`], bd DAS-Backup-Manager-hoh): two
/// stop timeouts, one start timeout and [`HELPER_RESTART_MARGIN`], never less
/// than [`HELPER_RESTART_FLOOR`]; `infinity` or a value that cannot be read
/// waits [`HELPER_RESTART_CAP`], so not knowing makes the wait longer, never
/// shorter.
const HELPER_RESTART_FLOOR: Duration = Duration::from_secs(300);

/// Added to the unit's own timeouts: systemd's job handling and the bus-name
/// claim take a moment beyond them.
const HELPER_RESTART_MARGIN: Duration = Duration::from_secs(30);

/// The wait when the unit's timeouts are `infinity` or cannot be read. A
/// restart still running after it is reported as failed, and the upgrade's
/// locks are let go with the helper perhaps still the old one: setup says so.
const HELPER_RESTART_CAP: Duration = Duration::from_secs(30 * 60);

/// How long a `systemctl try-restart` of the helper may take under setup's
/// locks, from the unit's `TimeoutStopUSec` and `TimeoutStartUSec` as
/// `systemctl show --value` prints them. See [`HELPER_RESTART_FLOOR`].
/// The further stop stages a drop-in adding `ExecStop` or `ExecStopPost`
/// would give are not counted: the shipped unit has neither.
fn helper_restart_limit(stop: &str, start: &str) -> Duration {
    match (systemd_span(stop), systemd_span(start)) {
        (Some(stop), Some(start)) => {
            (stop * 2 + start + HELPER_RESTART_MARGIN).max(HELPER_RESTART_FLOOR)
        }
        _ => HELPER_RESTART_CAP,
    }
}

/// A time span as systemd prints one (`10s`, `1min 30s`, `500ms`, `2d`),
/// whole seconds and below dropped to the millisecond. `None` for
/// `infinity`, for nothing, and for anything it does not recognise — a
/// bound must never come from a guess.
fn systemd_span(text: &str) -> Option<Duration> {
    let text = text.trim();
    if text == "0" {
        return Some(Duration::ZERO);
    }
    if text.is_empty() || text == "infinity" {
        return None;
    }
    let mut total = Duration::ZERO;
    for part in text.split_whitespace() {
        let digits = part.bytes().take_while(u8::is_ascii_digit).count();
        let (number, unit) = part.split_at(digits);
        let number: u64 = number.parse().ok()?;
        let micros: u64 = match unit {
            "us" => 1,
            "ms" => 1_000,
            "s" => 1_000_000,
            "min" => 60_000_000,
            "h" => 3_600_000_000,
            "d" => 86_400_000_000,
            _ => return None,
        };
        total += Duration::from_micros(number.checked_mul(micros)?);
    }
    Some(Duration::from_millis(total.as_millis() as u64))
}

/// The D-Bus helper's unit.
const HELPER_UNIT: &str = "btrdasd-helper.service";

/// The command that restarts the helper once nothing needs it.
const HELPER_RESTART_LATER: &str = "sudo systemctl try-restart btrdasd-helper.service";

/// What restarting the D-Bus helper asks of the host.
struct HelperHost<'a> {
    /// The unit's `ActiveState`, as `systemctl show --value` prints it.
    active_state: &'a dyn Fn() -> Result<String, String>,
    /// The unit's `RefuseManualStop`, as `systemctl show --value` prints it
    /// (`yes` or `no`). Read only when a `try-restart` was refused.
    refuses_manual_stop: &'a dyn Fn() -> Result<String, String>,
    /// `systemctl`, one invocation per call — bounded on the host by the
    /// unit's own timeouts ([`helper_restart_limit`]).
    systemctl: UnitRunner<'a>,
}

/// Restart the D-Bus helper so it runs the binary just installed. `_held` is
/// the proof that the caller holds setup's locks, from before the first file
/// was written until after this returns.
///
/// `btrdasd-helper` runs as root for as long as the system does, and nothing
/// else restarts it: an upgrade that leaves it running leaves the GUI on the
/// old binary. An old one cannot read a run whose snapshot counts are unknown
/// — NULL since schema 4 (bd DAS-Backup-Manager-6wt) — so the GUI history
/// fails with an error and shows nothing, the very symptom the upgrade fixes.
///
/// Restarting kills whatever job the helper runs, and a job killed mid-mount
/// leaves the target mounted (bd DAS-Backup-Manager-jgm). Every job that
/// mounts a backup target holds the maintenance lock, and setup holds it now,
/// so none is mounting. A GUI backup asked for meanwhile finds the singleton
/// held and declines; a restore or index job waits for the maintenance lock —
/// in the new helper until setup lets go, or in the old one, which cancels it
/// as it stops: it ends without a `JobFinished` signal (bd
/// DAS-Backup-Manager-hoh). Holding the locks cannot stall the restart: the
/// helper claims its bus name, which is what systemd's start job waits for,
/// before it can take any lock (its `main`, in `src/bin/btrdasd-helper.rs`).
/// Not knowing — the unit's state could not be read, or the restart failed or
/// did not return in time — is an error: the helper may still be the old
/// binary.
fn restart_helper(
    config: &Config,
    host: &HelperHost,
    _held: &SetupLocks,
    say: &mut dyn FnMut(String),
) -> Result<HelperRestart, String> {
    if config.init.system != crate::setup::config::InitSystem::Systemd {
        say(format!(
            "The D-Bus helper is not a systemd unit on this init system: if btrdasd-helper \
             is running, restart it — it keeps running the binary it started with, and one \
             older than {} cannot read a run whose snapshot counts are unknown.",
            buttered_dasd::VERSION
        ));
        return Ok(HelperRestart::Deferred);
    }
    let not_restarted = || format!("{HELPER_UNIT} was not restarted — see above");
    let state = match (host.active_state)() {
        Ok(state) => state.trim().to_string(),
        Err(e) => {
            say(format!(
                "ERROR: cannot tell whether {HELPER_UNIT} is running ({e}) — not restarted. \
                 If it is running, restart it when no backup or restore job is: \
                 {HELPER_RESTART_LATER}"
            ));
            return Err(not_restarted());
        }
    };
    if !matches!(state.as_str(), "active" | "activating" | "reloading") {
        say(format!(
            "{HELPER_UNIT} is {state}: nothing to restart — D-Bus starts the helper from the \
             new binary when it is next needed."
        ));
        return Ok(HelperRestart::Done);
    }
    match (host.systemctl)(&["try-restart", HELPER_UNIT]) {
        Ok(()) => {
            say(format!(
                "Restarted {HELPER_UNIT}: the D-Bus helper now runs the binary just installed."
            ));
            Ok(HelperRestart::Done)
        }
        Err(e) if (host.refuses_manual_stop)().is_ok_and(|v| v.trim() == "yes") => {
            restart_helper_by_signal(host, &e, say).map_err(|()| not_restarted())
        }
        Err(e) => {
            say(format!(
                "ERROR: could not restart {HELPER_UNIT} ({e}). The running helper may be the \
                 old binary, and the GUI history fails on a run whose snapshot counts are \
                 unknown. See systemctl status {HELPER_UNIT} and journalctl -u {HELPER_UNIT}, \
                 then run: sudo systemctl restart {HELPER_UNIT}"
            ));
            Err(not_restarted())
        }
    }
}

/// Restart a helper whose unit refuses a stop job (`RefuseManualStop=yes`,
/// set by a drop-in this project does not ship), so `try-restart` was refused
/// with `refused` (bd DAS-Backup-Manager-sp78.15). The caller holds setup's
/// locks, so no job in the helper is mounting: `systemctl kill --wait` sends
/// the unit's processes SIGTERM — what a stop job would send — without a stop
/// job, and waits until they are gone; `start` then runs the binary just
/// installed. A start without the wait could find the old helper still
/// running and do nothing. Either call failing or not returning in time is an
/// error: the helper may still be the old binary.
fn restart_helper_by_signal(
    host: &HelperHost,
    refused: &str,
    say: &mut dyn FnMut(String),
) -> Result<HelperRestart, ()> {
    match (host.systemctl)(&["kill", "--wait", HELPER_UNIT])
        .and_then(|()| (host.systemctl)(&["start", HELPER_UNIT]))
    {
        Ok(()) => {
            say(format!(
                "Restarted {HELPER_UNIT} by signal: the unit refuses a manual stop \
                 (RefuseManualStop=yes), so the old helper was sent SIGTERM and the unit started \
                 again. The D-Bus helper now runs the binary just installed."
            ));
            Ok(HelperRestart::Done)
        }
        Err(e) => {
            say(format!(
                "ERROR: could not restart {HELPER_UNIT}: the unit refuses a manual stop \
                 ({refused}), and restarting it by signal failed ({e}). The running helper may \
                 be the old binary. See systemctl status {HELPER_UNIT}, then, when no backup or \
                 restore job is running: sudo systemctl kill --wait {HELPER_UNIT} && sudo \
                 systemctl start {HELPER_UNIT}"
            ));
            Err(())
        }
    }
}

/// What [`prepare_upgrade`] hands on: the config to install from, and —
/// when the `btrbk.conf` renderer refuses it (bd xtnq) — why. A refused
/// config was not saved; the upgrade still retires old units and restarts
/// the helper, then fails with the refusal.
struct Prepared {
    config: Config,
    refused: Option<String>,
}

/// Everything `upgrade` does before regenerating files: load the config at
/// `config_path`, stamp it with this binary's version, migrate it, and write
/// it back only if either changed it — unless the renderer refuses it: then
/// nothing is written and the migrations are said as pending. Progress and
/// warnings go to `say`, one line per call.
fn prepare_upgrade(
    config_path: &Path,
    relay_up: RelayProbe,
    say: &mut dyn FnMut(String),
) -> Result<Prepared, Box<dyn std::error::Error>> {
    if !config_path.exists() {
        return Err(format!(
            "No config found at {}. Run 'btrdasd setup' first.",
            config_path.display()
        )
        .into());
    }

    let mut config = Config::load(config_path)?;
    let old_version = config.general.version.clone();
    config.general.version = buttered_dasd::VERSION.to_string();

    let migrations = migrate_config(&mut config);

    let (refused, moved) = judge_upgrade(&config, config_path);
    if let Some(why) = refused {
        for change in &migrations {
            say(format!(
                "Migration pending, not saved (the upgrade is refused): {change}"
            ));
        }
        return Ok(Prepared {
            config,
            refused: Some(why),
        });
    }
    for change in &migrations {
        say(format!("Migrating config: {change}"));
    }
    if let Some((from, to)) = moved {
        say(format!(
            "Moved the local recovery documents {} -> {}",
            from.display(),
            to.display()
        ));
    }

    if needs_save(&old_version, &config.general.version, &migrations) {
        if old_version != config.general.version {
            say(format!(
                "Updating config version: {} -> {}",
                old_version, config.general.version
            ));
        }
        config.save(config_path)?;
    }

    // The relay is a hard dependency of email reporting now. Warn rather than
    // fail: a backup whose report cannot be sent is still a completed backup,
    // and the report is always written to disk regardless.
    for line in relay_warning(&config, relay_up) {
        say(line);
    }
    Ok(Prepared {
        config,
        refused: None,
    })
}

/// Whether the upgrade has anything to write back: the version stamp moved,
/// or a migration changed the config.
fn needs_save(old_version: &str, new_version: &str, migrations: &[String]) -> bool {
    old_version != new_version || !migrations.is_empty()
}

/// The lines warning that email is enabled but nothing listens at the relay;
/// none when email is off or the relay answers. A warning, never a failure.
fn relay_warning(config: &Config, relay_up: RelayProbe) -> Vec<String> {
    if !config.email.enabled || relay_up(config) {
        return Vec::new();
    }
    vec![
        format!(
            "Warning: email is enabled but nothing is listening on {}:{}",
            config.email.smtp_host, config.email.smtp_port
        ),
        "  Reports will be saved to disk but not delivered.".to_string(),
        "  Check the local mail relay: systemctl status postfix".to_string(),
    ]
}

/// The upgrade's refusals, judged before anything is saved, and the move of
/// the local recovery documents made when none applies: `(refusal, moved)`.
/// A config the btrbk.conf renderer refuses (bd xtnq), or one `validate`
/// rejects — as the nightly sync does before it regenerates btrbk.conf (bd
/// DAS-Backup-Manager-31q) — is refused before the version stamp or a
/// migration is saved. The documents move out of the config's directory (bd
/// DAS-Backup-Manager-5237.6) is made first of all the changes, and one that
/// fails is a refusal like the others: nothing is said as migrated, and the
/// upgrade still retires old units and restarts the helper (bd
/// DAS-Backup-Manager-5237.13).
fn judge_upgrade(
    config: &Config,
    config_path: &Path,
) -> (Option<String>, Option<(PathBuf, PathBuf)>) {
    let errors = config.validate();
    let refused = if errors.is_empty() {
        GeneratedFiles::generate(config).err()
    } else {
        Some(format!("config.toml is not valid: {}", errors.join("; ")))
    };
    let (refused, docs_move) = match refused {
        Some(why) => (Some(why), None),
        None => match plan_docs_move(config, config_path) {
            Ok(m) => (None, m),
            Err(why) => (Some(why), None),
        },
    };
    match (refused, docs_move) {
        (None, Some((from, to))) => match std::fs::rename(&from, &to) {
            Ok(()) => (None, Some((from, to))),
            Err(e) => (
                Some(format!(
                    "cannot move {} to {} ({e}) — nothing was changed; move it by hand (a different filesystem needs a copy) and run the upgrade again",
                    from.display(),
                    to.display()
                )),
                None,
            ),
        },
        (refused, _) => (refused, None),
    }
}

/// The move of the local recovery documents out of the config's directory,
/// `(from, to)`, or `None` when there is nothing to move: the legacy
/// `<config dir>/docs` ([`legacy_local_docs_dir`]) to the directory
/// [`local_docs_dir`] names. Refused, naming the legacy path, when that path
/// is a link or not a directory, when the destination cannot be resolved,
/// or when anything is already there — never merged, never followed.
fn plan_docs_move(
    config: &Config,
    config_path: &Path,
) -> Result<Option<(PathBuf, PathBuf)>, String> {
    let from = legacy_local_docs_dir(config_path);
    let meta = match std::fs::symlink_metadata(&from) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("cannot look at {} ({e})", from.display())),
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(format!(
            "{} is not a directory (a link or a file): the local recovery documents now live outside the config's directory — move what it holds there by hand and remove it",
            from.display()
        ));
    }
    let to = local_docs_dir(config, config_path)
        .map_err(|e| format!("cannot move {}: {e}", from.display()))?;
    match std::fs::symlink_metadata(&to) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Some((from, to))),
        Ok(_) => Err(format!(
            "{} and {} both exist: the local recovery documents belong in the second only — merge them by hand, remove the first, and run the upgrade again",
            from.display(),
            to.display()
        )),
        Err(e) => Err(format!("cannot look at {} ({e})", to.display())),
    }
}

/// Check: validate config, verify manifest files, report dependency status.
pub fn check() -> Result<(), Box<dyn std::error::Error>> {
    check_with(
        Path::new(CONFIG_FILE),
        Path::new(MANIFEST_FILE),
        &CheckProbes {
            relay_up: &relay_reachable,
            export_db: &|| command_stdout("udevadm", &["info", "--export-db"]),
            io_rule: &|| {
                read_installed_io_rule(Path::new(crate::setup::templates::UDEV_IO_SCHEDULER_RULES))
            },
            active_scheduler: &|devpath| {
                std::fs::read_to_string(format!("/sys{devpath}/queue/scheduler"))
                    .map_err(|e| e.to_string())
            },
            scrub_unit: &|| {
                command_stdout(
                    "systemctl",
                    &[
                        "show",
                        "-p",
                        "LoadState,Nice,IOSchedulingClass,IOSchedulingPriority",
                        "das-scrub.service",
                    ],
                )
            },
            dependencies: &crate::setup::detect::check_dependencies,
        },
        &mut |line| println!("{line}"),
    )
}

/// What `check` has to ask the running host, as opposed to read from the
/// config and manifest it is pointed at.
struct CheckProbes<'a> {
    relay_up: RelayProbe<'a>,
    /// udev's database, as `udevadm info --export-db` prints it.
    export_db: &'a dyn Fn() -> Result<String, String>,
    /// The installed I/O-scheduler udev rule: its text, `None` when the file is
    /// absent, `Err` when it cannot be read.
    io_rule: &'a dyn Fn() -> Result<Option<String>, String>,
    /// A block device's `queue/scheduler`, given its udev `P:` path.
    active_scheduler: &'a dyn Fn(&str) -> Result<String, String>,
    /// The effective priority of `das-scrub.service`, as
    /// `systemctl show -p Nice,IOSchedulingClass,IOSchedulingPriority` prints it.
    scrub_unit: &'a dyn Fn() -> Result<String, String>,
    /// Dependency lookup, given whether email is enabled.
    dependencies: &'a dyn Fn(bool) -> Vec<crate::setup::detect::DepStatus>,
}

/// One line of the `setup --check` report. The check that makes the line
/// decides its status (bd DAS-Backup-Manager-3gzs.13); nothing reads it back
/// out of the wording. A continuation line has none: it belongs to the line
/// above it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckLine {
    status: Option<LineStatus>,
    text: String,
}

impl CheckLine {
    fn new(status: Option<LineStatus>, text: impl Into<String>) -> Self {
        Self {
            status,
            text: text.into(),
        }
    }
    fn ok(text: impl Into<String>) -> Self {
        Self::new(Some(LineStatus::Ok), text)
    }
    fn warn(text: impl Into<String>) -> Self {
        Self::new(Some(LineStatus::Warn), text)
    }
    fn fail(text: impl Into<String>) -> Self {
        Self::new(Some(LineStatus::Fail), text)
    }
    /// A line that belongs to the one above it, and takes its status.
    fn more(text: impl Into<String>) -> Self {
        Self::new(None, text)
    }
}

/// One topic of the `setup --check` report: what was looked at and the
/// lines it printed (their wording is the report functions' own).
struct CheckSection {
    name: &'static str,
    lines: Vec<CheckLine>,
}

/// How a `setup --check` line reads: fine, to look at, or broken.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum LineStatus {
    Ok,
    Warn,
    Fail,
}

impl LineStatus {
    fn word(self) -> &'static str {
        match self {
            Self::Ok => "OK",
            Self::Warn => "WARN",
            Self::Fail => "FAIL",
        }
    }
}

/// A report line with the indented lines that belong to it, and its status.
type LineGroup = (LineStatus, Vec<String>);

/// The report as the operator reads it (spec rule 2, 3, 7): the lines that
/// need a reader first, status word first, each with the lines that belong to
/// it; then each topic's routine lines; then one RESULT row per topic. Every
/// line of `sections` appears exactly once.
fn render_check(sections: &[CheckSection]) -> Vec<String> {
    let mut out = vec!["━━ btrdasd setup --check ━━".to_string()];
    // Split each section into the groups (a line and its continuations).
    let groups = |sec: &CheckSection| -> Vec<LineGroup> {
        let mut g: Vec<LineGroup> = Vec::new();
        for line in &sec.lines {
            match (line.status, g.last_mut()) {
                (Some(st), _) => g.push((st, vec![line.text.clone()])),
                (None, Some(last)) => last.1.push(line.text.clone()),
                (None, None) => g.push((LineStatus::Ok, vec![line.text.clone()])),
            }
        }
        g
    };
    let all: Vec<(&CheckSection, Vec<LineGroup>)> =
        sections.iter().map(|s| (s, groups(s))).collect();

    let flagged: Vec<&LineGroup> = all
        .iter()
        .flat_map(|(_, g)| g.iter())
        .filter(|(st, _)| *st != LineStatus::Ok)
        .collect();
    if !flagged.is_empty() {
        out.push(String::new());
        out.push("── NEEDS ATTENTION ──".to_string());
        for (st, lines) in flagged {
            out.push(format!("  {:<5} {}", st.word(), lines[0]));
            out.extend(
                lines[1..]
                    .iter()
                    .map(|l| format!("{:8}{}", "", l.trim_start())),
            );
        }
    }
    for (sec, g) in &all {
        let routine: Vec<&String> = g
            .iter()
            .filter(|(st, _)| *st == LineStatus::Ok)
            .flat_map(|(_, l)| l.iter())
            .collect();
        if routine.is_empty() {
            continue;
        }
        out.push(String::new());
        out.push(format!("── {} ──", sec.name));
        out.extend(routine.into_iter().map(|l| format!("  {l}")));
    }
    out.push(String::new());
    out.push("RESULT".to_string());
    for (sec, g) in &all {
        if g.is_empty() {
            continue;
        }
        let worst = g.iter().map(|(st, _)| *st).max().unwrap_or(LineStatus::Ok);
        let bad = g.iter().filter(|(st, _)| *st != LineStatus::Ok).count();
        let why = if bad == 0 {
            String::new()
        } else {
            format!(
                "{bad} line{} to read, listed above",
                if bad == 1 { "" } else { "s" }
            )
        };
        out.push(
            format!("  {:<24}{:<6}{why}", sec.name, worst.word())
                .trim_end()
                .to_string(),
        );
    }
    out
}

/// `check` against an explicit config and manifest, with the host probes
/// supplied by the caller. The report goes to `say`, one line per call.
fn check_with(
    config_path: &Path,
    manifest_path: &Path,
    probes: &CheckProbes,
    say: &mut dyn FnMut(String),
) -> Result<(), Box<dyn std::error::Error>> {
    for line in render_check(&check_sections(config_path, manifest_path, probes)?) {
        say(line);
    }
    Ok(())
}

/// What `check` found, by topic. The lines are the report functions' own;
/// how they are laid out is [`render_check`]'s.
fn check_sections(
    config_path: &Path,
    manifest_path: &Path,
    probes: &CheckProbes,
) -> Result<Vec<CheckSection>, Box<dyn std::error::Error>> {
    let mut sections: Vec<CheckSection> = Vec::new();
    let mut section = |name: &'static str, lines: Vec<CheckLine>| {
        sections.push(CheckSection { name, lines });
    };
    if !config_path.exists() {
        section(
            "Config",
            vec![
                CheckLine::fail(format!("Config not found at {}", config_path.display())),
                CheckLine::more("  Run: sudo btrdasd setup"),
            ],
        );
        return Ok(sections);
    }
    let mut lines = vec![CheckLine::ok(format!(
        "Config found: {}",
        config_path.display()
    ))];

    let text = std::fs::read_to_string(config_path)?;
    let config = Config::from_toml(&text)?;
    let errors = config.validate();
    if errors.is_empty() {
        lines.push(CheckLine::ok("Config is valid"));
    } else {
        for err in &errors {
            lines.push(CheckLine::fail(format!("Config error: {}", err)));
        }
    }
    // A key nothing reads (a typo the save keeps): warned, never an error.
    for w in buttered_dasd::config::unknown_key_warnings(&text)? {
        lines.push(CheckLine::warn(format!("Config warning: {w}")));
    }
    section("Config", lines);

    // A config that still names the Bridge port is valid but undeliverable —
    // report it here rather than letting the next backup discover it.
    if config.email.enabled {
        let mut lines = Vec::new();
        let relay = format!("{}:{}", config.email.smtp_host, config.email.smtp_port);
        if (probes.relay_up)(&config) {
            lines.push(CheckLine::ok(format!("Mail relay reachable at {relay}")));
        } else {
            lines.push(CheckLine::fail(format!(
                "Mail relay UNREACHABLE at {relay}"
            )));
            if config.email.smtp_port == 1025 {
                lines.push(CheckLine::more(
                    "  Port 1025 is Protonmail Bridge, which this version no longer uses.",
                ));
                lines.push(CheckLine::more("  Fix with: sudo btrdasd setup --upgrade"));
            } else {
                lines.push(CheckLine::more(
                    "  Reports will be saved to disk but not delivered.",
                ));
            }
        }
        section("Mail relay", lines);
    }

    let mut lines = Vec::new();
    if manifest_path.exists() {
        let content = std::fs::read_to_string(manifest_path)?;
        let total = content.lines().count();
        let missing: Vec<&str> = content
            .lines()
            .filter(|line| !Path::new(line.trim()).exists())
            .collect();
        if missing.is_empty() {
            lines.push(CheckLine::ok(format!(
                "All {} generated files present",
                total
            )));
        } else {
            lines.push(CheckLine::fail(format!(
                "{} of {} generated files missing:",
                missing.len(),
                total
            )));
            for m in &missing {
                lines.push(CheckLine::more(format!("    {}", m)));
            }
            lines.push(CheckLine::more("  Fix with: sudo btrdasd setup --upgrade"));
        }
    } else {
        lines.push(CheckLine::warn(
            "No manifest found. Files may be from a manual install.",
        ));
    }
    section("Generated files", lines);

    // Is the scrub unit running at the priority setup would write? Read back
    // from systemd, not from the unit file: that also catches a drop-in that
    // overrides it. Only systemd has the unit (bd DAS-Backup-Manager-su1b.1).
    if config.init.system == crate::setup::config::InitSystem::Systemd {
        section("Scrub unit", scrub_priority_report((probes.scrub_unit)()));
    }

    // Are the targets hidden from udisks2? Read back from udev rather than
    // from the rule file: a rule that exists and matches nothing looks
    // installed and does nothing (bd DAS-Backup-Manager-a10).
    let export_db = (probes.export_db)();
    section("Target mount UUIDs", mount_uuid_report(&export_db, &config));
    section(
        "I/O scheduler rule",
        io_scheduler_rule_report((probes.io_rule)(), &config),
    );
    section(
        "I/O scheduler, drives",
        io_scheduler_live_report(&export_db, probes.active_scheduler, &config),
    );
    section(
        "Recovery ESP names",
        recovery_esp_name_report(&export_db, &config),
    );
    section("udisks visibility", udisks_report(export_db, &config));

    let mut lines = Vec::new();
    for dep in &(probes.dependencies)(config.email.enabled) {
        if let Some(path) = &dep.path {
            lines.push(CheckLine::ok(format!("{} ({})", dep.name, path)));
        } else if dep.required {
            lines.push(CheckLine::fail(format!(
                "{} (required, not found)",
                dep.name
            )));
        } else {
            lines.push(CheckLine::warn(format!(
                "{} (optional, not found)",
                dep.name
            )));
        }
    }
    section("Dependencies", lines);

    Ok(sections)
}

/// Remove a list of file paths, silently skipping any that don't exist.
/// Returns the count of files successfully removed.
fn remove_paths(paths: &[String]) -> usize {
    let mut removed = 0;
    for p in paths {
        let path = Path::new(p);
        if path.exists() && std::fs::remove_file(path).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// Return the list of all files installed by `cmake --install`.
/// The `prefix` is the install prefix (e.g., `/usr` or `/usr/local`).
///
/// Mirrors the `install()` rules in CMakeLists.txt and gui/CMakeLists.txt and
/// must change with them. Every entry is a file this project installs — never
/// a directory, least of all one shared with other software: the list is
/// handed to `remove_file`.
fn cmake_installed_paths(prefix: &str) -> Vec<String> {
    let p = |suffix: &str| format!("{prefix}/{suffix}");
    vec![
        // Binaries
        p("bin/btrdasd"),
        p("bin/btrdasd-gui"),
        p("libexec/btrdasd-helper"),
        // LEGACY FFI artifacts. The C-ABI library was removed in 0.7.22.2
        // (bd DAS-Backup-Manager-5xo) and is no longer built or installed, but
        // hosts installed at 0.7.22.1 or earlier still carry these two files.
        // They stay on the uninstall list so a full uninstall cleans them up;
        // remove these entries only once no supported host can still have them.
        p("lib/libbuttered_dasd_ffi.so"),
        p("include/btrdasd_ffi.h"),
        // D-Bus
        p("share/dbus-1/system.d/org.dasbackup.Helper1.conf"),
        p("share/dbus-1/system-services/org.dasbackup.Helper1.service"),
        // Polkit
        p("share/polkit-1/actions/org.dasbackup.policy"),
        // Man page
        p("share/man/man1/btrdasd.1"),
        // Shell completions
        p("share/bash-completion/completions/btrdasd"),
        p("share/zsh/site-functions/_btrdasd"),
        p("share/fish/vendor_completions.d/btrdasd.fish"),
        // Desktop entry and icon
        p("share/applications/org.theboscoclub.btrdasd-gui.desktop"),
        p("share/icons/hicolor/scalable/apps/btrdasd-gui.svg"),
        // XML GUI
        p("share/kxmlgui5/btrdasd-gui/btrdasd-gui.rc"),
        // Backup scripts (cmake-installed, separate from setup-generated)
        p("lib/das-backup/backup-run.sh"),
        p("lib/das-backup/backup-verify.sh"),
        p("lib/das-backup/boot-archive-cleanup.sh"),
        p("lib/das-backup/das-wipe-all-drives-and-partition-from-scratch.sh"),
        p("lib/das-backup/install-backup-timer.sh"),
        p("lib/das-backup/recovery-os-vm.sh"),
        p("lib/das-backup/config/btrbk.conf"),
        // The VM definition recovery-os-vm.sh defines the domain from. The
        // domain itself, and its NVRAM, belong to libvirt and are left alone.
        p("lib/das-backup/libvirt/recovery-os-updater.xml"),
        // The helper's unit. Under the prefix like everything else:
        // CMakeLists.txt gives it the relative destination
        // `lib/systemd/system`. Units were listed at a fixed
        // `/lib/systemd/system`, which is the same place only for `/usr` on a
        // merged-/usr host; for any other prefix it missed the installed units
        // and named files this install never wrote.
        p("lib/systemd/system/btrdasd-helper.service"),
        // LEGACY backup units. CMake stopped installing them in bd
        // DAS-Backup-Manager-7rf — `btrdasd setup` writes its own to
        // /etc/systemd/system — but hosts installed before still carry them,
        // and `setup --upgrade` removes only the copies under /usr and
        // /usr/local whose bytes it recognises (`super::retired_units`). They
        // stay on this list, like the FFI artifacts, until no supported host
        // can still have them.
        p("lib/systemd/system/das-backup.service"),
        p("lib/systemd/system/das-backup-full.service"),
        p("lib/systemd/system/das-backup.timer"),
        p("lib/systemd/system/das-backup-full.timer"),
    ]
}

/// Where an absolute path lands under `root`. With the real root, `/`, that
/// is the path itself.
fn under_root(root: &Path, absolute: &str) -> PathBuf {
    root.join(absolute.trim_start_matches('/'))
}

/// Full uninstall: remove generated files (manifest), then cmake-installed
/// files, and stop the D-Bus helper. `_held`: the caller holds setup's locks
/// ([`SetupLocks`]), as for [`uninstall`] — and no job in the helper is
/// mounting when it is stopped.
pub fn uninstall_all(
    remove_db: bool,
    _held: &SetupLocks,
) -> Result<(), Box<dyn std::error::Error>> {
    uninstall_all_with(
        Path::new("/"),
        Path::new(CONFIG_FILE),
        Path::new(MANIFEST_FILE),
        remove_db,
        &|args| command_status(SYSTEMCTL, args),
    )
}

/// `uninstall_all` with the cmake-installed tree looked for under `root`
/// (for testing). The manifest's entries and the database path are absolute
/// and are used as written.
fn uninstall_all_with(
    root: &Path,
    config_path: &Path,
    manifest_path: &Path,
    remove_db: bool,
    systemctl: UnitRunner,
) -> Result<(), Box<dyn std::error::Error>> {
    // Determine the install prefix from config (default /usr) BEFORE anything
    // is removed: the manifest lists config.toml, so phase 1 deletes it. Read
    // afterwards, the load always failed and every full uninstall fell back to
    // /usr — leaving an install under any other prefix in place.
    // An unreadable config here does not mean "/usr" — it means we are guessing,
    // and everything installed under a different prefix will silently survive
    // the "full" uninstall (bd DAS-Backup-Manager-8wx).
    let prefix = match Config::load(config_path) {
        Ok(c) => c.general.install_prefix,
        Err(e) => {
            eprintln!(
                "Warning: could not read {} ({e}) — assuming the default install \
                 prefix /usr; files installed under any other prefix will be LEFT BEHIND",
                config_path.display()
            );
            "/usr".to_string()
        }
    };

    // Phase 1: run the standard uninstall (manifest files, timers, config dir)
    uninstall_with(
        config_path,
        manifest_path,
        remove_db,
        &under_root(root, SCHEDULE_UNIT_DIR),
        systemctl,
    )?;

    // Phase 2: stop the helper service
    if let Err(e) = systemctl(&["disable", "--now", "btrdasd-helper.service"]) {
        eprintln!("Warning: btrdasd-helper.service may still be enabled: {e}");
    }

    // Phase 3: remove the cmake-installed files under that prefix
    let paths: Vec<String> = cmake_installed_paths(&prefix)
        .iter()
        .map(|p| under_root(root, p).to_string_lossy().into_owned())
        .collect();
    let removed = remove_paths(&paths);
    println!("Removed {} cmake-installed files.", removed);

    // Phase 4: clean up directories
    let libdir = under_root(root, &format!("{prefix}/lib/das-backup"));
    if libdir.exists()
        && let Err(e) = std::fs::remove_dir_all(&libdir)
    {
        eprintln!("Warning: could not remove {}: {e}", libdir.display());
    }
    // Bare `remove_dir`: best-effort, and failing because the database is still
    // there is the normal outcome.
    let _ = std::fs::remove_dir(under_root(root, "/var/lib/das-backup"));

    if let Err(e) = systemctl(&["daemon-reload"]) {
        eprintln!("Warning: {e}");
    }

    println!("Full uninstall complete.");
    Ok(())
}

// ---------------------------------------------------------------------------
// Tests (TDD — written first, implementation follows)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::setup::config::*;
    use buttered_dasd::scrub::FileLock;
    use std::os::unix::fs::PermissionsExt;

    /// The helper restart is bounded by the unit's own timeouts, never by a
    /// fixed figure an override could outlast (bd DAS-Backup-Manager-hoh):
    /// two stop timeouts (SIGTERM, then the SIGKILL wait), one start timeout
    /// and a margin, never less than the old 300 s; `infinity` or a value
    /// that cannot be read waits the documented cap — longer, never shorter.
    #[test]
    fn the_helper_restart_waits_as_long_as_the_units_own_timeouts() {
        let secs = |stop: &str, start: &str| helper_restart_limit(stop, start).as_secs();
        assert_eq!(secs("10s", "15s"), 300, "the shipped unit: the 300 s floor");
        assert_eq!(secs("1min 30s", "1min 30s"), 300, "upstream defaults");
        assert_eq!(secs("5min", "2min"), 2 * 300 + 120 + 30);
        assert_eq!(
            secs("2min 30s", "500ms"),
            2 * 150 + 30,
            "rounded down to whole seconds"
        );
        assert_eq!(
            secs("1h", "15s"),
            2 * 3600 + 15 + 30,
            "longer than the cap: its own"
        );
        let cap = HELPER_RESTART_CAP.as_secs();
        assert_eq!(cap, 30 * 60, "the documented cap is 30 minutes");
        assert_eq!(secs("infinity", "15s"), cap);
        assert_eq!(secs("10s", "infinity"), cap);
        assert_eq!(secs("", "15s"), cap, "unread");
        assert_eq!(secs("ten seconds", "15s"), cap, "unparsable");
        assert_eq!(secs("10x", "15s"), cap, "unknown unit");
    }

    #[test]
    fn a_systemd_time_span_is_read_in_every_unit_it_prints() {
        let d = |s: &str| systemd_span(s).map(|d| d.as_millis());
        assert_eq!(d("10s"), Some(10_000));
        assert_eq!(d("1min 30s"), Some(90_000));
        assert_eq!(d("1h 2min 3s 4ms"), Some(3_723_004));
        assert_eq!(d("2d"), Some(172_800_000));
        assert_eq!(d("750us"), Some(0));
        assert_eq!(d("0"), Some(0));
        assert_eq!(d("infinity"), None);
        assert_eq!(d(""), None);
        assert_eq!(d("s"), None);
        assert_eq!(d("5 s"), None, "a number without its unit");
        // Forms not read, on purpose: the caller then waits the cap.
        for unread in ["500\u{b5}s", "1.500s", "1min 30.5s"] {
            assert_eq!(d(unread), None, "{unread}");
            assert_eq!(helper_restart_limit(unread, "15s"), HELPER_RESTART_CAP);
            assert_eq!(helper_restart_limit("10s", unread), HELPER_RESTART_CAP);
        }
    }

    /// Install into a throwaway prefix and hand back the paths used.
    fn install_into(dir: &Path) -> (PathBuf, PathBuf) {
        let config_path = dir.join("etc/das-backup/config.toml");
        let manifest_path = dir.join("etc/das-backup/.manifest");
        std::fs::create_dir_all(config_path.parent().unwrap()).unwrap();
        let config = Config::default();
        install_to_prefix(&config, dir, &config_path, &manifest_path).unwrap();
        (config_path, manifest_path)
    }

    /// bd xtnq D1: a config whose top level reaches a mirror installs
    /// nothing — not config.toml, not btrbk.conf — and says why.
    #[test]
    fn an_install_whose_top_level_reaches_a_mirror_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("etc/das-backup/config.toml");
        let manifest_path = dir.path().join("etc/das-backup/.manifest");
        let config = crate::setup::templates::tests::top_level_to_a_mirror();
        let why = install_to_prefix(&config, dir.path(), &config_path, &manifest_path)
            .unwrap_err()
            .to_string();
        assert!(why.contains("recovery-a"), "{why}");
        assert!(!config_path.exists());
        assert!(!dir.path().join("etc/btrbk/btrbk.conf").exists());
    }

    /// Records trimmed from a real `udevadm info --export-db` (2026-10-01):
    /// a recovery drive's ESP and btrfs partitions, both legs of the RAID-1
    /// pair, and an unrelated optical drive.
    fn export_db(sdj2_ignore: bool, sdl1_ignore: bool) -> String {
        let ign = |on: bool| if on { "E: UDISKS_IGNORE=1\n" } else { "" };
        format!(
            "P: /devices/x/block/sdj/sdj1\nN: sdj1\nE: DEVNAME=/dev/sdj1\n\
             E: SUBSYSTEM=block\nE: ID_SERIAL_SHORT=SERIAL04\n\
             E: ID_FS_UUID=ABCD-0003\nE: ID_FS_TYPE=vfat\n\
             \n\
             P: /devices/x/block/sdj/sdj2\nN: sdj2\nE: DEVNAME=/dev/sdj2\n\
             E: SUBSYSTEM=block\nE: ID_SERIAL_SHORT=SERIAL04\n\
             E: ID_FS_UUID=5eed0008-0000-4000-8000-000000000008\nE: ID_FS_TYPE=btrfs\n{}\
             \n\
             P: /devices/x/block/sdi/sdi1\nN: sdi1\nE: DEVNAME=/dev/sdi1\n\
             E: SUBSYSTEM=block\nE: ID_SERIAL_SHORT=SERIAL11\n\
             E: ID_FS_UUID=5eed0016-0000-4000-8000-000000000016\nE: ID_FS_TYPE=btrfs\n\
             E: UDISKS_IGNORE=1\n\
             \n\
             P: /devices/x/block/sdl/sdl1\nN: sdl1\nE: DEVNAME=/dev/sdl1\n\
             E: SUBSYSTEM=block\nE: ID_SERIAL_SHORT=REPLACEMENT\n\
             E: ID_FS_UUID=5eed0016-0000-4000-8000-000000000016\nE: ID_FS_TYPE=btrfs\n{}\
             \n\
             P: /devices/x/block/sr0\nN: sr0\nE: DEVNAME=/dev/sr0\n\
             E: SUBSYSTEM=block\nE: ID_SERIAL_SHORT=USB_Storage\n",
            ign(sdj2_ignore),
            ign(sdl1_ignore),
        )
    }

    fn exposure_target(label: &str, serials: &[&str], uuid: Option<&str>) -> Target {
        Target {
            label: label.to_string(),
            serial: serials.first().map(|s| s.to_string()).unwrap_or_default(),
            serials: serials.iter().map(|s| s.to_string()).collect(),
            mount_uuid: uuid.map(str::to_string),
            mount: format!("/mnt/{label}"),
            role: TargetRole::Primary,
            retention: Retention {
                weekly: 0,
                monthly: 0,
                daily: 7,
                yearly: 0,
            },
            display_name: String::new(),
            esp_partuuid: None,
        }
    }

    fn exposure_config() -> Config {
        let mut config = Config::default();
        config
            .targets
            .push(exposure_target("recovery-A", &["SERIAL04"], None));
        config.targets.push(exposure_target(
            "pair",
            &["SERIAL11", "SERIAL12"],
            Some("5eed0016-0000-4000-8000-000000000016"),
        ));
        config
            .targets
            .push(exposure_target("unplugged", &["NOTHERE"], None));
        config
    }

    #[test]
    fn udisks_exposure_reports_every_target_hidden_when_all_carry_the_flag() {
        let found = udisks_exposure(&export_db(true, true), &exposure_config());
        assert_eq!(found.len(), 3);
        assert_eq!(found[0].label, "recovery-A");
        // The ESP on the same drive shares the serial but is not btrfs, so it
        // is not this target's device.
        assert_eq!(found[0].hidden, vec!["/dev/sdj2".to_string()]);
        assert!(found[0].exposed.is_empty());
        // sdl1's serial is not in the config: it is matched by filesystem UUID.
        assert_eq!(
            found[1].hidden,
            vec!["/dev/sdi1".to_string(), "/dev/sdl1".to_string()]
        );
        assert!(found[1].exposed.is_empty());
    }

    #[test]
    fn udisks_exposure_names_a_device_missing_the_flag() {
        let found = udisks_exposure(&export_db(false, false), &exposure_config());
        assert_eq!(found[0].exposed, vec!["/dev/sdj2".to_string()]);
        assert!(found[0].hidden.is_empty());
        assert_eq!(found[1].exposed, vec!["/dev/sdl1".to_string()]);
        assert_eq!(found[1].hidden, vec!["/dev/sdi1".to_string()]);
    }

    #[test]
    fn udisks_exposure_keeps_an_absent_target_distinct_from_a_hidden_one() {
        // "No device matched" must not read as "nothing exposed".
        let found = udisks_exposure(&export_db(true, true), &exposure_config());
        assert_eq!(found[2].label, "unplugged");
        assert!(found[2].hidden.is_empty() && found[2].exposed.is_empty());
        assert_eq!(found[2].verdict(), ExposureVerdict::NotAttached);
        assert_eq!(found[0].verdict(), ExposureVerdict::Hidden);
        let exposed = udisks_exposure(&export_db(false, true), &exposure_config());
        assert_eq!(exposed[0].verdict(), ExposureVerdict::Exposed);
        // A target with one hidden leg and one exposed leg is exposed.
        let half = udisks_exposure(&export_db(true, false), &exposure_config());
        assert_eq!(half[1].verdict(), ExposureVerdict::Exposed);
    }

    #[test]
    fn command_stdout_separates_output_from_a_failed_or_missing_command() {
        assert_eq!(
            command_stdout("sh", &["-c", "printf hello"]),
            Ok("hello".to_string())
        );
        // Output printed before a failure is not an answer.
        let err = command_stdout("sh", &["-c", "printf partial; exit 3"]).unwrap_err();
        assert!(
            err.contains("sh -c printf partial; exit 3 exited with"),
            "{err}"
        );
        let err = command_stdout("/nonexistent/das-no-such-binary", &[]).unwrap_err();
        assert!(err.contains("could not be run"), "{err}");
    }

    /// The printed text of report lines, without their status.
    fn texts(lines: &[CheckLine]) -> Vec<String> {
        lines.iter().map(|l| l.text.clone()).collect()
    }

    #[test]
    fn udisks_report_says_hidden_exposed_or_absent_per_target() {
        let lines = texts(&udisks_report(
            Ok(export_db(false, true)),
            &exposure_config(),
        ));
        assert_eq!(
            lines,
            vec![
                "Target recovery-A EXPOSED to udisks — a desktop login can automount /dev/sdj2"
                    .to_string(),
                "  Fix with: sudo btrdasd setup --upgrade".to_string(),
                "Target pair hidden from udisks (/dev/sdi1, /dev/sdl1)".to_string(),
                "Target unplugged not attached — udisks visibility could not be checked"
                    .to_string(),
            ]
        );
    }

    const ESP_A: &str = "5eed0025-0000-4000-8000-000000000025";
    const ESP_B: &str = "5eed0023-0000-4000-8000-000000000023";

    /// A partition record as `udevadm info --export-db` prints it.
    fn esp_record(devname: &str, partuuid: &str, name: &str) -> String {
        format!(
            "P: /devices/x/block/{devname}\nN: {devname}\nE: DEVNAME=/dev/{devname}\n\
             E: SUBSYSTEM=block\nE: DEVTYPE=partition\nE: ID_FS_TYPE=vfat\n\
             E: ID_PART_ENTRY_UUID={partuuid}\nE: ID_PART_ENTRY_NAME={name}\n\n"
        )
    }

    fn esp_config(partuuids: &[Option<&str>]) -> Config {
        let mut config = Config::default();
        for (i, pu) in partuuids.iter().enumerate() {
            let mut t = exposure_target(&format!("rec-{i}"), &["SERIAL04"], None);
            t.role = TargetRole::Mirror;
            t.esp_partuuid = pu.map(str::to_string);
            config.targets.push(t);
        }
        config
    }

    fn status_texts(lines: &[CheckLine]) -> Vec<(Option<LineStatus>, String)> {
        lines.iter().map(|l| (l.status, l.text.clone())).collect()
    }

    #[test]
    fn recovery_esp_name_report_fails_an_attached_esp_without_the_name() {
        let db = esp_record("sdj1", ESP_A, "EFI system partition");
        let lines = recovery_esp_name_report(&Ok(db), &esp_config(&[Some(ESP_A)]));
        let got = status_texts(&lines);
        assert_eq!(got[0].0, Some(LineStatus::Fail));
        assert!(
            got[0].1.contains("rec-0") && got[0].1.contains("fwupd may mount"),
            "{got:?}"
        );
        assert!(got[0].1.contains("/dev/sdj1"), "{got:?}");
        assert_eq!(got[1].0, None);
        assert!(
            got[1].1.contains("setup --upgrade")
                && got[1].1.contains("udevadm trigger --action=change")
        );
    }

    #[test]
    fn recovery_esp_name_report_passes_an_esp_named_recovery() {
        let db = esp_record("sdj1", ESP_A, "RECOVERY");
        let lines = recovery_esp_name_report(&Ok(db), &esp_config(&[Some(ESP_A)]));
        let got = status_texts(&lines);
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!(got[0].0, Some(LineStatus::Ok));
        assert!(got[0].1.contains("rec-0") && got[0].1.contains("RECOVERY"));
    }

    #[test]
    fn recovery_esp_name_report_does_not_fail_an_unattached_esp() {
        let db = esp_record("sdj1", ESP_B, "EFI system partition");
        let lines = recovery_esp_name_report(&Ok(db), &esp_config(&[Some(ESP_A), None]));
        let got = status_texts(&lines);
        assert_eq!(got.len(), 1, "{got:?}");
        assert_ne!(got[0].0, Some(LineStatus::Fail));
        assert!(got[0].1.contains("not attached"), "{got:?}");
    }

    #[test]
    fn recovery_esp_name_report_matches_the_partuuid_case_insensitively() {
        let db = esp_record("sdj1", &ESP_A.to_uppercase(), "RECOVERY");
        let lines = recovery_esp_name_report(&Ok(db), &esp_config(&[Some(ESP_A)]));
        assert_eq!(lines[0].status, Some(LineStatus::Ok));
    }

    #[test]
    fn recovery_esp_name_report_flags_an_invalid_partuuid_and_an_unreadable_database() {
        let lines = recovery_esp_name_report(&Ok(String::new()), &esp_config(&[Some("bad\"")]));
        assert_eq!(lines[0].status, Some(LineStatus::Warn));
        assert!(lines[0].text.contains("not a PARTUUID"));
        let lines = recovery_esp_name_report(
            &Err("udevadm exited with 1".into()),
            &esp_config(&[Some(ESP_A)]),
        );
        assert_eq!(lines[0].status, Some(LineStatus::Warn));
        assert!(lines[0].text.contains("NOT checked"));
        // Nothing configured, nothing said.
        assert!(recovery_esp_name_report(&Err("x".into()), &esp_config(&[None])).is_empty());
    }

    #[test]
    fn mount_uuid_report_names_each_target_without_one_and_the_uuid_to_add() {
        let mut config = exposure_config();
        config
            .targets
            .push(exposure_target("blank", &["SERIAL04"], Some("")));
        let lines = texts(&mount_uuid_report(&Ok(export_db(true, true)), &config));
        assert_eq!(
            lines,
            vec![
                "Target recovery-A has no mount_uuid — found by drive serial only, and \
                 verified only as a mount point, not as its filesystem"
                    .to_string(),
                // The ESP on the same drive (vfat) is never offered.
                "  Its filesystem has UUID 5eed0008-0000-4000-8000-000000000008 — add  \
                 mount_uuid = \"5eed0008-0000-4000-8000-000000000008\"  to its [[target]] in \
                 config.toml"
                    .to_string(),
                "Target unplugged has no mount_uuid — found by drive serial only, and \
                 verified only as a mount point, not as its filesystem"
                    .to_string(),
                "  Its drive is not attached (or holds no BTRFS filesystem) — attach it and \
                 run setup --check again to read its UUID"
                    .to_string(),
                "Target blank has no mount_uuid — found by drive serial only, and verified \
                 only as a mount point, not as its filesystem"
                    .to_string(),
                "  Its filesystem has UUID 5eed0008-0000-4000-8000-000000000008 — add  \
                 mount_uuid = \"5eed0008-0000-4000-8000-000000000008\"  to its [[target]] in \
                 config.toml"
                    .to_string(),
            ],
            "the pair carries a mount_uuid and is not mentioned"
        );
    }

    #[test]
    fn mount_uuid_report_never_guesses_between_two_filesystems() {
        let mut config = Config::default();
        config
            .targets
            .push(exposure_target("mixed", &["SERIAL04", "SERIAL11"], None));
        let lines = texts(&mount_uuid_report(&Ok(export_db(true, true)), &config));
        assert_eq!(
            lines[1],
            "  Its drives carry more than one BTRFS filesystem \
             (5eed0008-0000-4000-8000-000000000008, 5eed0016-0000-4000-8000-000000000016) — \
             set mount_uuid by hand"
        );
        let lines = texts(&mount_uuid_report(
            &Err("udevadm exited with 1".into()),
            &config,
        ));
        assert_eq!(
            lines[1],
            "  Its filesystem UUID could not be looked up: udevadm exited with 1"
        );
        assert!(mount_uuid_report(&Ok(export_db(true, true)), &Config::default()).is_empty());
    }

    #[test]
    fn btrfs_uuids_for_serials_reads_each_uuid_once() {
        let db = export_db(true, true);
        assert_eq!(
            btrfs_uuids_for_serials(&db, &["SERIAL11".into(), "REPLACEMENT".into()]),
            vec!["5eed0016-0000-4000-8000-000000000016".to_string()],
            "two legs of one RAID-1 are one filesystem"
        );
        assert!(btrfs_uuids_for_serials(&db, &["NOTHERE".into()]).is_empty());
        assert!(btrfs_uuids_for_serials(&db, &[]).is_empty());
    }

    /// A config naming `SERIAL11` and `SERIAL12`, scheduler `mq-deadline`.
    fn scheduler_config() -> Config {
        let mut config = Config::default();
        config.das.io_scheduler = "mq-deadline".to_string();
        config
            .targets
            .push(exposure_target("pair", &["SERIAL11", "SERIAL12"], None));
        config
    }

    /// bd DAS-Backup-Manager-su1b.9: a rule file that is there but cannot be
    /// read (a directory in its place) is an error, not an absent file.
    #[test]
    fn an_unreadable_installed_io_rule_is_an_error_not_missing() {
        let dir = tempfile::tempdir().unwrap();
        let got = read_installed_io_rule(dir.path());
        assert!(
            matches!(&got, Err(e) if e.starts_with(&dir.path().display().to_string())),
            "{got:?}"
        );
        assert_eq!(read_installed_io_rule(&dir.path().join("absent")), Ok(None));
    }

    #[test]
    fn io_scheduler_rule_report_says_current_stale_or_missing() {
        let config = scheduler_config();
        let rule = crate::setup::templates::render_udev_io_scheduler(&config).unwrap();
        let said =
            |r: Result<Option<String>, String>, c: &Config| texts(&io_scheduler_rule_report(r, c));

        let current = said(Ok(Some(rule.clone())), &config);
        assert_eq!(current.len(), 1, "{current:?}");
        assert!(current[0].contains("current"), "{current:?}");
        assert!(current[0].contains("mq-deadline"), "{current:?}");

        let missing = said(Ok(None), &config);
        assert!(missing[0].contains("MISSING"), "{missing:?}");
        assert!(missing[1].contains("setup --upgrade"), "{missing:?}");

        let stale = said(Ok(Some(rule.replace("mq-deadline", "bfq"))), &config);
        assert!(stale[0].contains("STALE"), "{stale:?}");
        assert!(stale[1].contains("setup --upgrade"), "{stale:?}");

        let unread = said(Err("permission denied".into()), &config);
        assert_eq!(unread.len(), 1);
        assert!(
            unread[0].contains("NOT checked: permission denied"),
            "{unread:?}"
        );
    }

    #[test]
    fn io_scheduler_rule_report_with_no_scheduler_wants_no_rule() {
        let mut config = scheduler_config();
        config.das.io_scheduler = String::new();
        let none = texts(&io_scheduler_rule_report(Ok(None), &config));
        assert_eq!(none.len(), 1, "{none:?}");
        assert!(none[0].contains("not pinned"), "{none:?}");
        let left = texts(&io_scheduler_rule_report(
            Ok(Some("old rule\n".into())),
            &config,
        ));
        assert!(left[0].contains("STALE"), "{left:?}");
        assert!(left[1].contains("setup --upgrade"), "{left:?}");
    }

    /// Records trimmed from `udevadm info --export-db`: two whole disks of the
    /// pair (with a partition each), and an unrelated disk.
    fn disk_db() -> String {
        "P: /devices/x/block/sdi\nN: sdi\nE: DEVNAME=/dev/sdi\nE: DEVTYPE=disk\n\
         E: SUBSYSTEM=block\nE: ID_SERIAL_SHORT=SERIAL11\n\
         \n\
         P: /devices/x/block/sdi/sdi1\nN: sdi1\nE: DEVNAME=/dev/sdi1\nE: DEVTYPE=partition\n\
         E: SUBSYSTEM=block\nE: ID_SERIAL_SHORT=SERIAL11\nE: ID_FS_TYPE=btrfs\n\
         \n\
         P: /devices/x/block/sdj\nN: sdj\nE: DEVNAME=/dev/sdj\nE: DEVTYPE=disk\n\
         E: SUBSYSTEM=block\nE: ID_SERIAL_SHORT=SERIAL12\n\
         \n\
         P: /devices/x/block/sda\nN: sda\nE: DEVNAME=/dev/sda\nE: DEVTYPE=disk\n\
         E: SUBSYSTEM=block\nE: ID_SERIAL_SHORT=OTHER\n"
            .to_string()
    }

    #[test]
    fn active_scheduler_reads_the_bracketed_name() {
        assert_eq!(
            active_scheduler("mq-deadline kyber [bfq] none\n"),
            Some("bfq".to_string())
        );
        assert_eq!(active_scheduler("[none]"), Some("none".to_string()));
        assert_eq!(active_scheduler("mq-deadline bfq\n"), None);
        assert_eq!(active_scheduler(""), None);
    }

    #[test]
    fn io_scheduler_live_report_names_each_drive_off_the_scheduler() {
        let config = scheduler_config();
        let read = |p: &str| match p {
            "/devices/x/block/sdi" => Ok("[mq-deadline] kyber bfq none\n".to_string()),
            "/devices/x/block/sdj" => Ok("mq-deadline kyber [bfq] none\n".to_string()),
            other => panic!("read a device that is not a target's: {other}"),
        };
        let lines = texts(&io_scheduler_live_report(&Ok(disk_db()), &read, &config));
        assert_eq!(lines.len(), 3, "{lines:?}");
        assert_eq!(lines[0], "Drive /dev/sdi runs mq-deadline");
        assert!(
            lines[1].contains("Drive /dev/sdj runs bfq, not mq-deadline"),
            "{lines:?}"
        );
        assert!(lines[2].contains("setup --upgrade"), "{lines:?}");
    }

    #[test]
    fn io_scheduler_live_report_never_reads_a_failure_as_a_match() {
        let config = scheduler_config();
        let unread = |_: &str| Err("no such file".to_string());
        let lines = texts(&io_scheduler_live_report(&Ok(disk_db()), &unread, &config));
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(lines.iter().all(|l| l.contains("NOT read")), "{lines:?}");
        let db_down = texts(&io_scheduler_live_report(
            &Err("udevadm exited with 1".into()),
            &unread,
            &config,
        ));
        assert_eq!(db_down.len(), 1);
        assert!(db_down[0].contains("NOT checked: udevadm exited with 1"));
        let none = texts(&io_scheduler_live_report(
            &Ok(String::new()),
            &unread,
            &config,
        ));
        assert!(none[0].contains("No target drive attached"), "{none:?}");
        let mut off = scheduler_config();
        off.das.io_scheduler = String::new();
        assert!(io_scheduler_live_report(&Ok(disk_db()), &unread, &off).is_empty());
    }

    #[test]
    fn setup_check_reports_the_scheduler_rule_it_finds_installed() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = valid_config(dir.path());
        config.das.io_scheduler = "mq-deadline".to_string();
        let (config_path, manifest_path) = install_config_into(&config, dir.path());
        let rule = dir
            .path()
            .join("etc/udev/rules.d/99-das-backup-io-scheduler.rules");
        let lines = run_check(&config_path, &manifest_path, true, Ok(String::new()));
        assert!(
            lines
                .iter()
                .any(|l| l.contains("I/O scheduler rule") && l.contains("current")),
            "{lines:#?}"
        );
        std::fs::remove_file(&rule).unwrap();
        let lines = run_check(&config_path, &manifest_path, true, Ok(String::new()));
        assert!(
            lines
                .iter()
                .any(|l| l.contains("I/O scheduler rule") && l.contains("MISSING")),
            "{lines:#?}"
        );
    }

    #[test]
    fn install_writes_the_io_scheduler_rule_and_a_later_empty_scheduler_removes_it() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = valid_config(dir.path());
        config.das.io_scheduler = "mq-deadline".to_string();
        let (config_path, manifest_path) = install_config_into(&config, dir.path());
        let rule = dir
            .path()
            .join("etc/udev/rules.d/99-das-backup-io-scheduler.rules");
        let text = std::fs::read_to_string(&rule).unwrap();
        assert!(text.contains("ENV{ID_SERIAL_SHORT}==\"ABC123\""), "{text}");
        assert!(
            text.contains("ATTR{queue/scheduler}=\"mq-deadline\""),
            "{text}"
        );
        let manifest = std::fs::read_to_string(&manifest_path).unwrap();
        assert!(manifest.contains(&rule.to_string_lossy().to_string()));

        // The scheduler is unset and setup runs again: no rule, none listed.
        config.das.io_scheduler = String::new();
        install_to_prefix(&config, dir.path(), &config_path, &manifest_path).unwrap();
        assert!(!rule.exists(), "stale rule left on disk");
        let manifest = std::fs::read_to_string(&manifest_path).unwrap();
        assert!(!manifest.contains("io-scheduler"), "{manifest}");
    }

    #[test]
    fn uninstall_removes_the_io_scheduler_rule_the_manifest_lists() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = valid_config(dir.path());
        config.das.io_scheduler = "mq-deadline".to_string();
        let (_c, manifest_path) = install_config_into(&config, dir.path());
        let rule = dir
            .path()
            .join("etc/udev/rules.d/99-das-backup-io-scheduler.rules");
        assert!(rule.is_file());
        let (_removed, problems) = uninstall_from_manifest(&manifest_path);
        assert!(problems.is_empty(), "{problems:?}");
        assert!(!rule.exists());
    }

    #[test]
    fn udev_trigger_args_match_the_target_serials_only() {
        let config = scheduler_config();
        assert_eq!(
            io_scheduler_trigger_args(&config),
            Some(vec![
                "trigger".to_string(),
                "--action=change".to_string(),
                "--subsystem-match=block".to_string(),
                "--property-match=ID_SERIAL_SHORT=SERIAL11".to_string(),
                "--property-match=ID_SERIAL_SHORT=SERIAL12".to_string(),
            ])
        );
        let mut off = scheduler_config();
        off.das.io_scheduler = String::new();
        assert_eq!(io_scheduler_trigger_args(&off), None);
        let mut bad = scheduler_config();
        bad.targets[0].serials = vec!["a\"b".to_string()];
        assert_eq!(io_scheduler_trigger_args(&bad), None);
    }

    #[test]
    fn udisks_report_never_reads_an_unreadable_database_as_nothing_exposed() {
        let lines = texts(&udisks_report(
            Err("udevadm exited with 1".to_string()),
            &exposure_config(),
        ));
        assert_eq!(
            lines,
            vec!["udisks visibility NOT checked: udevadm exited with 1".to_string()]
        );
    }

    #[test]
    fn run_udevadm_reports_success_and_failure_differently() {
        // Exercises the real binary: a verb it accepts, and one it rejects.
        if crate::setup::detect::which("udevadm") {
            assert_eq!(run_udevadm(&["--version"]), Ok(()));
            let err = run_udevadm(&["no-such-verb"]).unwrap_err();
            assert!(err.contains("udevadm no-such-verb exited with"), "{err}");
        }
    }

    #[test]
    fn install_writes_the_udev_rule_into_the_prefix_and_manifest() {
        let dir = tempfile::tempdir().unwrap();
        let (_, manifest_path) = install_into(dir.path());
        let rule = dir
            .path()
            .join("etc/udev/rules.d/99-das-backup-udisks-ignore.rules");
        assert!(rule.is_file());
        let manifest = std::fs::read_to_string(manifest_path).unwrap();
        assert!(manifest.contains(&rule.to_string_lossy().to_string()));
    }

    #[test]
    fn upgrade_prunes_files_that_left_the_generated_set() {
        // bd DAS-Backup-Manager-e23: the manifest was overwritten without diffing,
        // so a file that dropped out of the generated set stayed on disk looking
        // installed and supported while nothing maintained it.
        let dir = tempfile::tempdir().unwrap();
        let (_config_path, manifest_path) = install_into(dir.path());

        // Simulate a previous install that owned an extra file.
        let orphan = dir
            .path()
            .join("usr/lib/das-backup/dropped-by-a-later-release.sh");
        std::fs::create_dir_all(orphan.parent().unwrap()).unwrap();
        std::fs::write(&orphan, "#!/bin/bash\n").unwrap();
        let mut manifest = std::fs::read_to_string(&manifest_path).unwrap();
        manifest.push('\n');
        manifest.push_str(&orphan.to_string_lossy());
        std::fs::write(&manifest_path, manifest).unwrap();
        assert!(orphan.exists());

        // Re-install: the orphan is no longer generated, so it must go.
        install_into(dir.path());

        assert!(!orphan.exists(), "stale file was left on disk");
        let final_manifest = std::fs::read_to_string(&manifest_path).unwrap();
        assert!(!final_manifest.contains("dropped-by-a-later-release"));
    }

    #[test]
    fn upgrade_never_prunes_the_config_itself() {
        let dir = tempfile::tempdir().unwrap();
        let (config_path, _manifest) = install_into(dir.path());
        install_into(dir.path());
        assert!(config_path.exists(), "config must survive a re-install");
    }

    #[test]
    fn upgrade_keeps_a_script_newer_than_the_binary() {
        // bd DAS-Backup-Manager-2lj: scripts are embedded with include_str!, so a
        // btrdasd built BEFORE a script edit carries a stale copy. Re-running
        // `setup --upgrade` would silently overwrite the file cmake had just
        // refreshed. A file newer than the running binary must be left alone.
        let dir = tempfile::tempdir().unwrap();
        let (_c, _m) = install_into(dir.path());

        // Pick any installed .sh and make it look hand-updated after the build.
        let script = walk_installed_scripts(dir.path())
            .into_iter()
            .next()
            .expect("install should have produced at least one script");
        let sentinel = b"#!/bin/bash\n# edited after the binary was built\n";
        std::fs::write(&script, sentinel).unwrap();
        let future = std::time::SystemTime::now() + std::time::Duration::from_secs(3600);
        std::fs::File::options()
            .write(true)
            .open(&script)
            .unwrap()
            .set_modified(future)
            .unwrap();

        install_into(dir.path());

        assert_eq!(
            std::fs::read(&script).unwrap(),
            sentinel,
            "a script newer than the binary must not be overwritten by the embedded copy"
        );
    }

    #[test]
    fn upgrade_does_overwrite_a_script_older_than_the_binary() {
        // The complement: without this, "keep newer" could be implemented as
        // "never write", and upgrades would silently stop working.
        let dir = tempfile::tempdir().unwrap();
        install_into(dir.path());
        let script = walk_installed_scripts(dir.path())
            .into_iter()
            .next()
            .expect("install should have produced at least one script");
        std::fs::write(&script, b"stale contents\n").unwrap();
        let past = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1);
        std::fs::File::options()
            .write(true)
            .open(&script)
            .unwrap()
            .set_modified(past)
            .unwrap();

        install_into(dir.path());

        assert_ne!(
            std::fs::read(&script).unwrap(),
            b"stale contents\n".to_vec(),
            "an older script must still be refreshed"
        );
    }

    fn state_entry_config(base: &Path) -> Config {
        let mut config = valid_config(base);
        config.sources[0].subvolumes.push(SubvolConfig {
            name: "@/var/lib/das-backup".to_string(),
            snapshot_name: Some("das-state".to_string()),
            after_index: true,
            ..Default::default()
        });
        config
    }

    #[test]
    fn install_writes_the_state_conf_and_a_later_upgrade_without_it_removes_it() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("etc/btrbk/btrbk-state.conf");
        let (config_path, manifest_path) =
            install_config_into(&state_entry_config(dir.path()), dir.path());
        let text = std::fs::read_to_string(&state).expect("install writes the state conf");
        assert!(text.contains("das-state"), "{text}");
        assert!(manifest_lines(&manifest_path).contains(&state.to_string_lossy().into_owned()));

        // The entry is dropped: the upgrade removes the file.
        install_to_prefix(
            &valid_config(dir.path()),
            dir.path(),
            &config_path,
            &manifest_path,
        )
        .unwrap();
        assert!(!state.exists(), "a stale state conf must be removed");

        // A state conf the sync writer made, never in any manifest, goes too.
        std::fs::write(&state, "# written by the sync writer\n").unwrap();
        install_to_prefix(
            &valid_config(dir.path()),
            dir.path(),
            &config_path,
            &manifest_path,
        )
        .unwrap();
        assert!(
            !state.exists(),
            "an unlisted stale state conf must be removed"
        );
    }

    #[test]
    fn uninstall_removes_the_state_conf_even_when_the_manifest_does_not_list_it() {
        let dir = tempfile::tempdir().unwrap();
        let config = valid_config(dir.path());
        let (config_path, manifest_path) = install_config_into(&config, dir.path());
        let state = dir.path().join("etc/btrbk/btrbk-state.conf");
        std::fs::write(&state, "# written by the sync writer\n").unwrap();
        let systemctl = FakeSystemctl::new(&[]);
        uninstall_with(
            &config_path,
            &manifest_path,
            false,
            &units_dir(dir.path()),
            &|args| systemctl.run(args),
        )
        .unwrap();
        assert!(!state.exists());
    }

    #[test]
    fn uninstall_removes_the_state_conf_the_manifest_lists() {
        let dir = tempfile::tempdir().unwrap();
        let config = state_entry_config(dir.path());
        let (config_path, manifest_path) = install_config_into(&config, dir.path());
        let state = dir.path().join("etc/btrbk/btrbk-state.conf");
        assert!(state.exists());
        let systemctl = FakeSystemctl::new(&[]);
        uninstall_with(
            &config_path,
            &manifest_path,
            false,
            &units_dir(dir.path()),
            &|args| systemctl.run(args),
        )
        .unwrap();
        assert!(!state.exists());
    }

    #[test]
    fn upgrade_rewrites_a_config_derived_file_newer_than_the_binary() {
        // bd DAS-Backup-Manager-bwt. The 2lj staleness guard was applied to every
        // generated file, but btrbk.conf is rendered from Config, not embedded via
        // include_str!. Since a successful upgrade stamps it with `now` — always
        // newer than the binary — the guard then refused every subsequent rewrite,
        // and refused precisely when a config change was waiting. `setup --upgrade`
        // printed "Upgrade complete" while the edit stayed inert.
        let dir = tempfile::tempdir().unwrap();
        install_into(dir.path());

        let btrbk = dir.path().join("etc/btrbk/btrbk.conf");
        assert!(btrbk.exists(), "install should have produced btrbk.conf");

        // Make it look exactly like a file written by a prior successful upgrade:
        // different content, and an mtime after the running binary's.
        let stale = b"# a previous generation that must not survive\n";
        std::fs::write(&btrbk, stale).unwrap();
        let future = std::time::SystemTime::now() + std::time::Duration::from_secs(3600);
        std::fs::File::options()
            .write(true)
            .open(&btrbk)
            .unwrap()
            .set_modified(future)
            .unwrap();

        install_into(dir.path());

        assert_ne!(
            std::fs::read(&btrbk).unwrap(),
            stale.to_vec(),
            "a config-derived file must be regenerated regardless of its mtime"
        );
        assert!(
            String::from_utf8_lossy(&std::fs::read(&btrbk).unwrap())
                .contains("Generated by btrdasd setup"),
            "btrbk.conf must be the freshly rendered artifact, not the stale text"
        );
    }

    fn walk_installed_scripts(root: &Path) -> Vec<PathBuf> {
        let mut out = Vec::new();
        for entry in walkdir::WalkDir::new(root)
            .into_iter()
            .filter_map(Result::ok)
        {
            if entry.file_type().is_file()
                && entry.path().extension().and_then(|e| e.to_str()) == Some("sh")
            {
                out.push(entry.path().to_path_buf());
            }
        }
        out.sort();
        out
    }

    #[test]
    fn migrate_rewrites_bridge_port_to_relay_port() {
        let mut config = Config::default();
        config.email.enabled = true;
        config.email.smtp_port = 1025;

        let changes = migrate_config(&mut config);

        assert_eq!(config.email.smtp_port, 25);
        assert_eq!(changes.len(), 1, "one migration should have been reported");
        assert!(changes[0].contains("1025 -> 25"), "got: {}", changes[0]);
    }

    #[test]
    fn migrate_is_idempotent() {
        let mut config = Config::default();
        config.email.enabled = true;
        config.email.smtp_port = 1025;

        migrate_config(&mut config);
        // Second pass must be a no-op — `--upgrade` runs on every install.
        let changes = migrate_config(&mut config);

        assert_eq!(config.email.smtp_port, 25);
        assert!(changes.is_empty(), "second pass reported: {changes:?}");
    }

    #[test]
    fn migrate_preserves_a_deliberate_non_bridge_port() {
        // Only the exact Bridge port is rewritten. An operator running their
        // relay on a non-default port keeps it.
        let mut config = Config::default();
        config.email.enabled = true;
        config.email.smtp_port = 2525;

        let changes = migrate_config(&mut config);

        assert_eq!(config.email.smtp_port, 2525);
        assert!(changes.is_empty());
    }

    #[test]
    fn email_defaults_target_the_local_relay() {
        // A fresh install must not inherit the Bridge port from anywhere.
        let config = Config::default();
        assert_eq!(config.email.smtp_host, "127.0.0.1");
        assert_eq!(config.email.smtp_port, 25);
    }

    /// Serialize a valid config, then edit its `[email]` table textually to
    /// reproduce an on-disk file from before this release. Building the fixture
    /// from `Config::default()` rather than hand-writing one keeps it valid as
    /// unrelated sections gain required fields.
    fn config_toml_with_email_table(body: &str) -> String {
        let toml = Config::default()
            .to_toml()
            .expect("serialize default config");
        let start = toml.find("[email]").expect("default config has [email]");
        // The [email] table runs to the next table header or end of file.
        let rest = &toml[start + "[email]".len()..];
        let end = rest
            .find("\n[")
            .map(|i| start + "[email]".len() + i + 1)
            .unwrap_or(toml.len());
        format!("{}[email]\n{}\n{}", &toml[..start], body, &toml[end..])
    }

    #[test]
    fn bridge_era_config_without_new_keys_parses_to_relay_defaults() {
        // A config.toml predating the [email] keys must not deserialize to
        // port 0 / empty host — serde defaults carry it onto the relay.
        let toml = config_toml_with_email_table("enabled = true");

        let config = Config::from_toml(&toml).expect("parse config with a minimal [email] table");

        assert_eq!(config.email.smtp_host, "127.0.0.1");
        assert_eq!(config.email.smtp_port, 25);
        assert_eq!(config.email.from, "backup@localhost");
        assert_eq!(config.email.to, "root@localhost");
        // Scoped to email: the fixture has no sources/targets, so the config as
        // a whole is legitimately invalid for unrelated reasons.
        let email_errors: Vec<_> = config
            .validate()
            .into_iter()
            .filter(|e| e.contains("smtp") || e.contains("Email"))
            .collect();
        assert!(
            email_errors.is_empty(),
            "email defaults must satisfy validation: {email_errors:?}"
        );
    }

    #[test]
    fn bridge_era_auth_key_is_ignored_not_fatal() {
        // The live config carries `auth = "starttls"`. The field is gone; serde
        // must skip it rather than fail the whole load and take backups down.
        let toml = config_toml_with_email_table(
            r#"enabled = true
smtp_host = "127.0.0.1"
smtp_port = 1025
from = "someone@example.com"
to = "someone@example.com"
auth = "starttls""#,
        );

        let mut config =
            Config::from_toml(&toml).expect("an unknown [email] key must not fail the load");

        assert_eq!(config.email.smtp_port, 1025, "fixture should start on 1025");
        migrate_config(&mut config);
        assert_eq!(config.email.smtp_port, 25);
        // The dropped key must not survive a save/load round trip either.
        let round_tripped = Config::from_toml(&config.to_toml().unwrap()).unwrap();
        assert_eq!(round_tripped.email.smtp_port, 25);
        assert!(!config.to_toml().unwrap().contains("auth ="));
    }

    #[test]
    fn install_creates_files_and_manifest() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path();

        let mut config = Config::default();
        config.general.install_prefix = base.join("usr/local").to_str().unwrap().to_string();
        config.sources.push(Source {
            label: "test".to_string(),
            volume: "/test".to_string(),
            subvolumes: vec![SubvolConfig {
                name: "@".to_string(),
                snapshot_name: None,
                ..Default::default()
            }],
            device: "/dev/sda".to_string(),
            snapshot_dir: ".btrbk-snapshots".into(),
            target_subdirs: vec![],
            target_labels: vec![],
            static_subvolumes: Vec::new(),
        });
        config.targets.push(Target {
            label: "tgt".to_string(),
            serial: "ABC123".to_string(),
            serials: vec!["ABC123".to_string()],
            mount_uuid: None,
            mount: "/mnt/tgt".to_string(),
            role: TargetRole::Primary,
            retention: Retention {
                weekly: 4,
                monthly: 2,
                daily: 0,
                yearly: 0,
            },
            display_name: String::new(),
            esp_partuuid: None,
        });

        let config_path = base.join("etc/das-backup/config.toml");
        let manifest_path = base.join("etc/das-backup/.manifest");

        let result = install_to_prefix(&config, base, &config_path, &manifest_path);
        assert!(result.is_ok());
        assert!(config_path.exists());
        assert!(manifest_path.exists());

        let manifest = std::fs::read_to_string(&manifest_path).unwrap();
        assert!(manifest.contains("btrbk.conf"));
        assert!(manifest.contains("backup-run.sh"));
    }

    #[test]
    fn uninstall_all_removes_cmake_files() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path();

        // Simulate cmake-installed files
        let bin_dir = base.join("usr/bin");
        let libexec_dir = base.join("usr/libexec");
        let lib_dir = base.join("usr/lib");
        std::fs::create_dir_all(&bin_dir).unwrap();
        std::fs::create_dir_all(&libexec_dir).unwrap();
        std::fs::create_dir_all(&lib_dir).unwrap();

        let btrdasd = bin_dir.join("btrdasd");
        let gui = bin_dir.join("btrdasd-gui");
        let helper = libexec_dir.join("btrdasd-helper");
        let ffi = lib_dir.join("libbuttered_dasd_ffi.so");
        std::fs::write(&btrdasd, "bin").unwrap();
        std::fs::write(&gui, "bin").unwrap();
        std::fs::write(&helper, "bin").unwrap();
        std::fs::write(&ffi, "lib").unwrap();

        let paths = vec![
            btrdasd.to_string_lossy().to_string(),
            gui.to_string_lossy().to_string(),
            helper.to_string_lossy().to_string(),
            ffi.to_string_lossy().to_string(),
        ];

        let removed = remove_paths(&paths);
        assert_eq!(removed, 4);
        assert!(!btrdasd.exists());
        assert!(!gui.exists());
        assert!(!helper.exists());
        assert!(!ffi.exists());
    }

    #[test]
    fn uninstall_removes_manifest_files() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path();

        let file1 = base.join("test1.txt");
        let file2 = base.join("test2.txt");
        std::fs::write(&file1, "content").unwrap();
        std::fs::write(&file2, "content").unwrap();

        let manifest = base.join(".manifest");
        std::fs::write(
            &manifest,
            format!("{}\n{}", file1.display(), file2.display()),
        )
        .unwrap();

        let (removed, problems) = uninstall_from_manifest(&manifest);
        assert_eq!(removed, 2);
        assert!(
            problems.is_empty(),
            "clean run reported problems: {problems:?}"
        );
        assert!(!file1.exists());
        assert!(!file2.exists());
    }

    /// An uninstall that could not do its job must say so. Both halves used to
    /// be silent: an unreadable manifest returned a bare `0`, and a file that
    /// would not delete was dropped by `.is_ok()` — so "Removed N files." and
    /// "Uninstall complete." were printed over a tree that was still installed.
    #[test]
    fn uninstall_from_manifest_reports_what_it_could_not_remove() {
        let dir = tempfile::TempDir::new().unwrap();
        let base = dir.path();

        // (a) manifest that cannot be read — a directory, so this holds for
        //     root too and needs no permission games.
        let unreadable = base.join("manifest-is-a-dir");
        std::fs::create_dir(&unreadable).unwrap();
        let (removed, problems) = uninstall_from_manifest(&unreadable);
        assert_eq!(removed, 0);
        assert!(
            problems
                .iter()
                .any(|p| p.contains("could not read manifest")),
            "an unreadable manifest must be reported, got: {problems:?}"
        );

        // (b) a listed entry that exists but cannot be removed by remove_file:
        //     a non-empty directory fails EISDIR/ENOTEMPTY for root as well.
        let undeletable = base.join("stubborn-dir");
        std::fs::create_dir(&undeletable).unwrap();
        std::fs::write(undeletable.join("child"), "x").unwrap();
        let good = base.join("ordinary.txt");
        std::fs::write(&good, "x").unwrap();
        let manifest = base.join(".manifest2");
        std::fs::write(
            &manifest,
            format!("{}\n{}", undeletable.display(), good.display()),
        )
        .unwrap();

        let (removed, problems) = uninstall_from_manifest(&manifest);
        // Positive control: the ordinary file WAS removed and counted, so the
        // reporting cannot be passing by declaring everything a problem.
        assert_eq!(removed, 1, "the ordinary file should still be removed");
        assert!(!good.exists());
        assert!(
            problems
                .iter()
                .any(|p| p.contains("could not remove") && p.contains("stubborn-dir")),
            "an undeletable entry must be reported, got: {problems:?}"
        );
        assert!(undeletable.exists(), "it really was not removed");
    }

    /// `ensure_db_dir` describes its failure instead of discarding it.
    #[test]
    fn ensure_db_dir_reports_a_directory_it_cannot_create() {
        let dir = tempfile::TempDir::new().unwrap();

        // Positive control first: a creatable parent succeeds.
        let ok_db = dir.path().join("var/lib/das-backup/backup-index.db");
        ensure_db_dir(&ok_db.to_string_lossy()).expect("a creatable parent must succeed");
        assert!(ok_db.parent().unwrap().is_dir());

        // A FILE where the parent directory needs to be: create_dir_all fails
        // ENOTDIR/EEXIST for root too.
        let blocker = dir.path().join("blocker");
        std::fs::write(&blocker, "x").unwrap();
        let bad_db = blocker.join("nested/backup-index.db");
        let err = ensure_db_dir(&bad_db.to_string_lossy())
            .expect_err("a parent that cannot be created must be an error");
        assert!(
            err.contains("could not create database directory"),
            "got: {err}"
        );
    }

    // -----------------------------------------------------------------------
    // Host seams: the runner, the schedule, and the cores of the root-only
    // entry points, each driven against a throwaway directory.
    // -----------------------------------------------------------------------

    /// A config that passes `validate()`, installed entirely under `base`:
    /// the database path is absolute, so it has to be pointed there too.
    fn valid_config(base: &Path) -> Config {
        let mut config = Config::default();
        config.general.db_path = base
            .join("var/lib/das-backup/backup-index.db")
            .to_string_lossy()
            .into_owned();
        config.sources.push(Source {
            label: "test".to_string(),
            volume: "/test".to_string(),
            subvolumes: vec![SubvolConfig {
                name: "@".to_string(),
                snapshot_name: None,
                ..Default::default()
            }],
            device: "/dev/sda".to_string(),
            snapshot_dir: ".btrbk-snapshots".into(),
            target_subdirs: vec![],
            target_labels: vec![],
            static_subvolumes: Vec::new(),
        });
        config
            .targets
            .push(exposure_target("tgt", &["ABC123"], None));
        config
    }

    fn installed_paths(base: &Path) -> (PathBuf, PathBuf) {
        (
            base.join("etc/das-backup/config.toml"),
            base.join("etc/das-backup/.manifest"),
        )
    }

    /// Where the schedule units would be under `base`.
    fn units_dir(base: &Path) -> PathBuf {
        base.join("etc/systemd/system")
    }

    /// Install `config` under `base`, as `install` does under `/`.
    fn install_config_into(config: &Config, base: &Path) -> (PathBuf, PathBuf) {
        let (config_path, manifest_path) = installed_paths(base);
        install_to_prefix(config, base, &config_path, &manifest_path).unwrap();
        (config_path, manifest_path)
    }

    /// The eight units setup writes, as the tests name them.
    const EIGHT_UNITS: [&str; 8] = [
        "das-backup.service",
        "das-backup.timer",
        "das-backup-full.service",
        "das-backup-full.timer",
        "das-scrub.service",
        "das-scrub.timer",
        "das-backup-doctor.service",
        "das-backup-doctor.timer",
    ];

    /// Only a file directly in systemd's directory is a unit: not the
    /// directory itself, nothing below it, nothing elsewhere.
    #[test]
    fn a_generated_path_is_a_unit_only_directly_in_systemds_directory() {
        assert_eq!(
            systemd_unit_name("/etc/systemd/system/das-backup.timer"),
            Some("das-backup.timer")
        );
        for not_a_unit in [
            "/etc/systemd/system/",
            "/etc/systemd/system",
            "/etc/systemd/system/das-backup.service.d/x.conf",
            "/etc/systemd/systemx/das-backup.timer",
            "/etc/btrbk/btrbk.conf",
        ] {
            assert_eq!(systemd_unit_name(not_a_unit), None, "{not_a_unit}");
        }
    }

    /// bd 5237.7: the units are files in a directory of their own; systemd's
    /// names for them are links to those files; the manifest holds both.
    #[test]
    fn install_writes_the_units_into_their_own_directory_and_links_them() {
        let dir = tempfile::tempdir().unwrap();
        let (_, manifest_path) = install_into(dir.path());
        let own = dir.path().join("etc/das-backup-units");
        let manifest = manifest_lines(&manifest_path);
        for unit in EIGHT_UNITS {
            let file = own.join(unit);
            let link = units_dir(dir.path()).join(unit);
            assert!(
                std::fs::symlink_metadata(&file).unwrap().is_file(),
                "{unit}"
            );
            assert_eq!(std::fs::read_link(&link).unwrap(), file, "{unit}");
            for path in [&file, &link] {
                assert!(
                    manifest.contains(&path.to_string_lossy().into_owned()),
                    "{} is not in the manifest: {manifest:?}",
                    path.display()
                );
            }
        }
    }

    /// bd 5237.7: units a previous version wrote as regular files in
    /// systemd's directory, and listed in its manifest, become the links —
    /// and the stale-file pass, which removes what the old manifest lists
    /// and the new one lacks, removes none of them.
    #[test]
    fn an_upgrade_turns_the_units_written_before_into_links_and_prunes_none() {
        let dir = tempfile::tempdir().unwrap();
        let (config_path, manifest_path) = installed_paths(dir.path());
        std::fs::create_dir_all(config_path.parent().unwrap()).unwrap();
        let systemd = units_dir(dir.path());
        std::fs::create_dir_all(&systemd).unwrap();
        let mut old = vec![config_path.to_string_lossy().into_owned()];
        for unit in EIGHT_UNITS {
            std::fs::write(systemd.join(unit), "old\n").unwrap();
            old.push(systemd.join(unit).to_string_lossy().into_owned());
        }
        std::fs::write(&manifest_path, old.join("\n")).unwrap();

        install_to_prefix(&Config::default(), dir.path(), &config_path, &manifest_path).unwrap();

        let own = dir.path().join("etc/das-backup-units");
        for unit in EIGHT_UNITS {
            assert_eq!(
                std::fs::read_link(systemd.join(unit)).unwrap(),
                own.join(unit),
                "{unit}"
            );
            assert_ne!(
                std::fs::read_to_string(systemd.join(unit)).unwrap(),
                "old\n",
                "{unit}"
            );
        }
    }

    /// bd 5237.7: a masked unit (a link to /dev/null at its name) refuses the
    /// install before its first write — root would write through the link.
    #[test]
    fn an_install_over_a_masked_unit_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let (config_path, manifest_path) = installed_paths(dir.path());
        let systemd = units_dir(dir.path());
        std::fs::create_dir_all(&systemd).unwrap();
        std::os::unix::fs::symlink("/dev/null", systemd.join("das-scrub.timer")).unwrap();

        let err = install_to_prefix(&Config::default(), dir.path(), &config_path, &manifest_path)
            .unwrap_err()
            .to_string();

        assert!(err.contains("systemctl unmask das-scrub.timer"), "{err}");
        assert!(!config_path.exists(), "config.toml was written");
        assert!(!manifest_path.exists(), "a manifest was written");
        assert!(!dir.path().join("etc/das-backup-units").exists());
        assert_eq!(
            std::fs::read_link(systemd.join("das-scrub.timer")).unwrap(),
            Path::new("/dev/null")
        );
    }

    fn manifest_lines(manifest_path: &Path) -> Vec<String> {
        std::fs::read_to_string(manifest_path)
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect()
    }

    /// Stands in for `systemctl`: records every invocation, and fails the ones
    /// whose arguments contain a string in `failing`.
    struct FakeSystemctl {
        calls: std::cell::RefCell<Vec<Vec<String>>>,
        failing: Vec<&'static str>,
    }

    impl FakeSystemctl {
        fn new(failing: &[&'static str]) -> Self {
            Self {
                calls: std::cell::RefCell::new(Vec::new()),
                failing: failing.to_vec(),
            }
        }

        fn run(&self, args: &[&str]) -> Result<(), String> {
            self.calls
                .borrow_mut()
                .push(args.iter().map(|a| a.to_string()).collect());
            if args.iter().any(|a| self.failing.contains(a)) {
                Err(format!("systemctl {} exited with 1", args.join(" ")))
            } else {
                Ok(())
            }
        }

        fn calls(&self) -> Vec<String> {
            self.calls.borrow().iter().map(|c| c.join(" ")).collect()
        }
    }

    /// bd 5237.7: each timer stopped first, then all eight units disabled in
    /// one call with no reload — never `disable --now`, which leaves a
    /// linked, armed timer failed.
    const UNINSTALL_UNIT_CALLS: [&str; 6] = [
        "stop das-backup.timer",
        "stop das-backup-full.timer",
        "stop das-scrub.timer",
        "stop das-backup-doctor.timer",
        "--no-reload disable das-backup.service das-backup.timer das-backup-full.service \
         das-backup-full.timer das-scrub.service das-scrub.timer das-backup-doctor.service \
         das-backup-doctor.timer",
        "daemon-reload",
    ];

    /// systemd's directory and the units directory under `base`, for
    /// `install_schedule`.
    fn schedule_dirs(base: &Path) -> (PathBuf, PathBuf) {
        (units_dir(base), base.join("etc/das-backup-units"))
    }

    /// `install_schedule` under `base`.
    fn install_schedule_in(
        base: &Path,
        config: &Config,
        systemctl: &FakeSystemctl,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (systemd, units) = schedule_dirs(base);
        install_schedule(
            config,
            &buttered_dasd::unit_links::UnitDirs {
                systemd: &systemd,
                units: &units,
            },
            &|args| systemctl.run(args),
        )
    }

    /// bd 5237.7 (was atq's `disable --now`): a scrub timer switched off in
    /// the config is stopped, disabled with no reload and linked again, so
    /// the unit stays and is never left failed.
    #[test]
    fn a_disabled_scrub_timer_is_stopped_disabled_and_linked_again() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = valid_config(dir.path());
        config.init.system = InitSystem::Systemd;
        config.scrub.enabled = false;
        install_config_into(&config, dir.path());
        let (systemd, _) = schedule_dirs(dir.path());
        // As `systemctl disable` does to a linked unit: its link goes too.
        let systemctl = FakeSystemctl::new(&[]);
        let (systemd_dir, units_dir) = schedule_dirs(dir.path());
        install_schedule(
            &config,
            &buttered_dasd::unit_links::UnitDirs {
                systemd: &systemd_dir,
                units: &units_dir,
            },
            &|args| {
                if args.contains(&"disable") {
                    std::fs::remove_file(systemd.join("das-scrub.timer")).unwrap();
                }
                systemctl.run(args)
            },
        )
        .unwrap();

        assert_eq!(
            systemctl.calls(),
            [
                "daemon-reload",
                "enable --now das-backup.timer",
                "enable --now das-backup-full.timer",
                "enable --now das-backup-doctor.timer",
                "stop das-scrub.timer",
                "--no-reload disable das-scrub.timer",
                "daemon-reload",
            ]
        );
        let (systemd, units) = schedule_dirs(dir.path());
        assert_eq!(
            std::fs::read_link(systemd.join("das-scrub.timer")).unwrap(),
            units.join("das-scrub.timer")
        );

        // One that will not stop is not unlinked, and fails the install.
        let systemctl = FakeSystemctl::new(&["stop"]);
        let err = install_schedule_in(dir.path(), &config, &systemctl).unwrap_err();
        assert!(
            err.to_string()
                .starts_with("1 systemd unit operation(s) failed"),
            "{err}"
        );
        assert_eq!(systemctl.calls().last().unwrap(), "stop das-scrub.timer");
    }

    #[test]
    fn command_status_separates_success_from_a_failed_or_missing_command() {
        assert_eq!(command_status("sh", &["-c", "exit 0"]), Ok(()));
        // A command that ran and failed is the case finding #5 was about: it
        // must not come back as Ok.
        let err = command_status("sh", &["-c", "exit 3"]).unwrap_err();
        assert!(err.contains("sh -c exit 3 exited with"), "{err}");
        let err = command_status("/nonexistent/das-no-such-binary", &["enable"]).unwrap_err();
        assert!(
            err.contains("/nonexistent/das-no-such-binary enable could not be run"),
            "{err}"
        );
    }

    fn schedule_ops(config: &Config) -> Vec<String> {
        schedule_unit_operations(config)
            .iter()
            .map(|op| op.join(" "))
            .collect()
    }

    #[test]
    fn schedule_enables_every_timer_and_the_scrub_timer_only_when_scrub_is_enabled() {
        let mut config = Config::default();
        config.init.system = InitSystem::Systemd;

        config.scrub.enabled = true;
        assert_eq!(
            schedule_ops(&config),
            vec![
                "daemon-reload",
                "enable --now das-backup.timer",
                "enable --now das-backup-full.timer",
                "enable --now das-scrub.timer",
                "enable --now das-backup-doctor.timer",
            ]
        );

        // bd DAS-Backup-Manager-atq: `enabled = false` must turn an already
        // enabled scrub timer OFF, not merely leave it alone — and must not
        // take the backup or doctor timers with it.
        config.scrub.enabled = false;
        assert_eq!(
            schedule_ops(&config),
            vec![
                "daemon-reload",
                "enable --now das-backup.timer",
                "enable --now das-backup-full.timer",
                "enable --now das-backup-doctor.timer",
            ]
        );
    }

    #[test]
    fn schedule_touches_no_systemd_unit_on_another_init_system() {
        // There the schedule is the generated cron entry; systemctl may not
        // even exist, and calling it would fail the whole install.
        for system in [InitSystem::Openrc, InitSystem::Sysvinit] {
            let mut config = Config::default();
            config.init.system = system;
            config.scrub.enabled = true;
            assert_eq!(schedule_ops(&config), Vec::<String>::new());

            let dir = tempfile::tempdir().unwrap();
            config.scrub.enabled = false;
            let systemctl = FakeSystemctl::new(&["daemon-reload", "--now", "stop"]);
            install_schedule_in(dir.path(), &config, &systemctl)
                .expect("nothing to run, so nothing can fail");
            assert_eq!(systemctl.calls(), Vec::<String>::new());
            assert!(!schedule_dirs(dir.path()).0.exists(), "no link is made");
        }
    }

    #[test]
    fn install_schedule_runs_every_operation_and_succeeds_when_all_do() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.init.system = InitSystem::Systemd;
        config.scrub.enabled = true;
        let systemctl = FakeSystemctl::new(&[]);

        install_schedule_in(dir.path(), &config, &systemctl).expect("every operation succeeded");

        assert_eq!(systemctl.calls(), schedule_ops(&config));
        assert_eq!(systemctl.calls().len(), 5);
    }

    #[test]
    fn install_schedule_fails_when_any_unit_operation_fails_but_still_attempts_the_rest() {
        // Finding #5: a schedule that was not installed is not an install that
        // succeeded. One failed timer must not stop the others being enabled,
        // and must not be reported as success.
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.init.system = InitSystem::Systemd;
        config.scrub.enabled = true;

        let systemctl = FakeSystemctl::new(&["das-backup.timer"]);
        let err = install_schedule_in(dir.path(), &config, &systemctl)
            .expect_err("a timer that could not be enabled must fail the install");
        assert!(
            err.to_string()
                .starts_with("1 systemd unit operation(s) failed"),
            "{err}"
        );
        assert_eq!(systemctl.calls(), schedule_ops(&config));

        let systemctl = FakeSystemctl::new(&["daemon-reload", "--now"]);
        let err = install_schedule_in(dir.path(), &config, &systemctl).unwrap_err();
        assert!(
            err.to_string()
                .starts_with("5 systemd unit operation(s) failed"),
            "{err}"
        );
        assert!(err.to_string().contains("NOT fully installed"), "{err}");
        assert_eq!(systemctl.calls(), schedule_ops(&config));
    }

    #[test]
    fn install_makes_scripts_executable_and_nothing_else() {
        let dir = tempfile::tempdir().unwrap();
        let (_, manifest_path) = install_config_into(&valid_config(dir.path()), dir.path());

        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let scripts = walk_installed_scripts(dir.path());
        assert!(!scripts.is_empty());
        for script in &scripts {
            // systemd and cron exec these directly.
            assert_eq!(mode(script), 0o755, "{}", script.display());
        }
        let mut others = 0;
        for entry in manifest_lines(&manifest_path) {
            let path = Path::new(&entry);
            if !scripts.iter().any(|s| s == path) {
                assert_eq!(mode(path) & 0o111, 0, "{entry} must not be executable");
                others += 1;
            }
        }
        assert!(others > 0, "the install also writes non-script files");
    }

    #[test]
    fn upgrade_overwrites_a_script_exactly_as_old_as_the_binary() {
        // The 2lj guard protects a script NEWER than the binary. One with the
        // same mtime is not newer — nothing says the embedded copy is stale —
        // so it is refreshed like any older file.
        let dir = tempfile::tempdir().unwrap();
        install_into(dir.path());
        let script = walk_installed_scripts(dir.path())
            .into_iter()
            .next()
            .expect("install should have produced at least one script");
        let exe_mtime = std::fs::metadata(std::env::current_exe().unwrap())
            .unwrap()
            .modified()
            .unwrap();
        std::fs::write(&script, b"same age as the binary\n").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&script)
            .unwrap()
            .set_modified(exe_mtime)
            .unwrap();
        assert_eq!(
            std::fs::metadata(&script).unwrap().modified().unwrap(),
            exe_mtime,
            "fixture must sit exactly on the boundary"
        );

        install_into(dir.path());

        assert_ne!(
            std::fs::read(&script).unwrap(),
            b"same age as the binary\n".to_vec(),
            "a script no newer than the binary must be refreshed"
        );
    }

    #[test]
    fn upgrade_never_prunes_the_config_under_another_spelling_of_its_path() {
        // The prune must compare paths, not strings: a manifest entry naming
        // the config some other way is still the config, and removing it
        // would leave the next backup with nothing to read.
        let dir = tempfile::tempdir().unwrap();
        let (config_path, manifest_path) = install_into(dir.path());
        let respelled = dir.path().join("etc/das-backup/./config.toml");
        assert_ne!(respelled.to_string_lossy(), config_path.to_string_lossy());
        let mut manifest = std::fs::read_to_string(&manifest_path).unwrap();
        manifest.push('\n');
        manifest.push_str(&respelled.to_string_lossy());
        std::fs::write(&manifest_path, manifest).unwrap();

        install_into(dir.path());

        assert!(
            config_path.exists(),
            "the config was pruned as a stale file"
        );
    }

    /// bd DAS-Backup-Manager-5237.14: a change of init system drops the
    /// units from the generated set. The unit's file goes first, so the link
    /// at systemd's name dangles by the time the stale-file pass reaches it,
    /// and must be removed all the same. A dangling link there that leads
    /// anywhere else is not one of ours, and stays.
    #[test]
    fn upgrade_to_another_init_system_leaves_no_dangling_unit_link() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = valid_config(dir.path());
        config.init.system = InitSystem::Systemd;
        let (_, manifest_path) = install_config_into(&config, dir.path());
        let (systemd, _) = schedule_dirs(dir.path());
        let ours = systemd.join("das-backup.timer");
        assert!(std::fs::symlink_metadata(&ours).is_ok());
        let foreign = dir.path().join("elsewhere-link");
        std::os::unix::fs::symlink(dir.path().join("not-mounted/unit"), &foreign).unwrap();
        let mut manifest = std::fs::read_to_string(&manifest_path).unwrap();
        manifest.push('\n');
        manifest.push_str(&foreign.to_string_lossy());
        std::fs::write(&manifest_path, manifest).unwrap();

        config.init.system = InitSystem::Sysvinit;
        install_config_into(&config, dir.path());

        assert!(
            std::fs::symlink_metadata(&ours).is_err(),
            "the unit's dangling link was left"
        );
        assert!(
            std::fs::symlink_metadata(&foreign).is_ok(),
            "a link that is not a unit's was removed"
        );
    }

    #[test]
    fn uninstall_without_a_manifest_touches_nothing() {
        // No manifest means this tool has nothing it can prove it installed.
        let dir = tempfile::tempdir().unwrap();
        let (config_path, manifest_path) = installed_paths(dir.path());
        Config::default().save(&config_path).unwrap();
        let systemctl = FakeSystemctl::new(&[]);

        uninstall_with(
            &config_path,
            &manifest_path,
            true,
            &units_dir(dir.path()),
            &|args| systemctl.run(args),
        )
        .unwrap();

        assert_eq!(systemctl.calls(), Vec::<String>::new());
        assert!(config_path.exists());
    }

    #[test]
    fn uninstall_disables_the_timers_and_removes_what_the_manifest_lists() {
        let dir = tempfile::tempdir().unwrap();
        let config = valid_config(dir.path());
        let (config_path, manifest_path) = install_config_into(&config, dir.path());
        let installed = manifest_lines(&manifest_path);
        assert!(installed.len() > 1);
        let db = PathBuf::from(&config.general.db_path);
        std::fs::write(&db, "index").unwrap();
        let systemctl = FakeSystemctl::new(&[]);

        uninstall_with(
            &config_path,
            &manifest_path,
            false,
            &units_dir(dir.path()),
            &|args| systemctl.run(args),
        )
        .unwrap();

        // A timer left enabled keeps firing at 03:00 against files that are
        // gone, so all four are disabled, then systemd is told.
        assert_eq!(systemctl.calls(), UNINSTALL_UNIT_CALLS);
        for entry in &installed {
            assert!(
                std::fs::symlink_metadata(entry).is_err(),
                "{entry} was left behind"
            );
        }
        assert!(!manifest_path.exists());
        assert!(
            !config_path.parent().unwrap().exists(),
            "an emptied config directory is removed"
        );
        // Not asked for, so the index survives.
        assert!(db.exists());
    }

    #[test]
    fn uninstall_keep_config_leaves_config_toml_and_removes_the_rest() {
        // A package's removal is not a purge (bd DAS-Backup-Manager-hzxr): the
        // manifest lists config.toml, and only --keep-config spares it.
        let dir = tempfile::tempdir().unwrap();
        let config = valid_config(dir.path());
        let (config_path, manifest_path) = install_config_into(&config, dir.path());
        let installed = manifest_lines(&manifest_path);
        assert!(installed.len() > 1);
        let db = PathBuf::from(&config.general.db_path);
        std::fs::write(&db, "index").unwrap();
        let before = std::fs::read(&config_path).unwrap();
        let systemctl = FakeSystemctl::new(&[]);

        uninstall_core(
            &config_path,
            &manifest_path,
            false,
            true,
            &units_dir(dir.path()),
            &|args| systemctl.run(args),
        )
        .unwrap();

        assert_eq!(std::fs::read(&config_path).unwrap(), before);
        assert!(config_path.parent().unwrap().exists());
        for entry in installed
            .iter()
            .filter(|e| Path::new(e.as_str()) != config_path)
        {
            assert!(
                std::fs::symlink_metadata(entry).is_err(),
                "{entry} was left behind"
            );
        }
        assert!(!manifest_path.exists());
        assert!(db.exists());
        assert_eq!(systemctl.calls(), UNINSTALL_UNIT_CALLS);
    }

    #[test]
    fn uninstall_removes_the_database_only_when_asked_and_keeps_operator_files() {
        let dir = tempfile::tempdir().unwrap();
        let config = valid_config(dir.path());
        let (config_path, manifest_path) = install_config_into(&config, dir.path());
        let db = PathBuf::from(&config.general.db_path);
        std::fs::write(&db, "index").unwrap();
        let operator_file = config_path.parent().unwrap().join("notes.txt");
        std::fs::write(&operator_file, "mine").unwrap();
        let systemctl = FakeSystemctl::new(&[]);

        uninstall_with(
            &config_path,
            &manifest_path,
            true,
            &units_dir(dir.path()),
            &|args| systemctl.run(args),
        )
        .unwrap();

        assert!(!db.exists(), "--remove-db was asked for");
        assert!(!config_path.exists());
        assert!(
            operator_file.exists(),
            "a file this tool did not install must survive the uninstall"
        );
    }

    /// A schedule pair as the helper writes it now: files in the units
    /// directory, systemd's names links to them; or as an older version wrote
    /// it: regular files in systemd's directory.
    fn write_schedule_pair(base: &Path, name: &str, linked: bool) -> [PathBuf; 2] {
        let systemd = units_dir(base);
        let own = base.join("etc/das-backup-units");
        std::fs::create_dir_all(&systemd).unwrap();
        std::fs::create_dir_all(&own).unwrap();
        ["service", "timer"].map(|suffix| {
            let file = format!("{name}.{suffix}");
            if linked {
                std::fs::write(own.join(&file), "[Unit]\n").unwrap();
                std::os::unix::fs::symlink(own.join(&file), systemd.join(&file)).unwrap();
            } else {
                std::fs::write(systemd.join(&file), "[Unit]\n").unwrap();
            }
            systemd.join(file)
        })
    }

    #[test]
    fn uninstall_retires_and_removes_a_schedule_pair_in_either_layout_and_leaves_another_projects_unit()
     {
        for linked in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let (config_path, manifest_path) =
                install_config_into(&valid_config(dir.path()), dir.path());
            let name = "das-recovery-os-update-both";
            let pair = write_schedule_pair(dir.path(), name, linked);
            let own = dir.path().join("etc/das-backup-units");
            let other = units_dir(dir.path()).join("someone-elses.timer");
            let other_own = own.join("someone-elses.service");
            std::fs::write(&other, "[Unit]\n").unwrap();
            std::fs::write(&other_own, "[Unit]\n").unwrap();
            let systemctl = FakeSystemctl::new(&[]);

            uninstall_with(
                &config_path,
                &manifest_path,
                false,
                &units_dir(dir.path()),
                &|args| systemctl.run(args),
            )
            .unwrap();

            // The pair is stopped, then disabled in one call without a
            // reload, then (files gone) systemd is told once, last.
            let mut expected: Vec<String> = UNINSTALL_UNIT_CALLS[..5]
                .iter()
                .map(|c| c.to_string())
                .collect();
            expected.push(format!("stop {name}.timer"));
            expected.push(format!("--no-reload disable {name}.service {name}.timer"));
            expected.push("daemon-reload".to_string());
            assert_eq!(systemctl.calls(), expected, "linked={linked}");
            for f in &pair {
                assert!(
                    std::fs::symlink_metadata(f).is_err(),
                    "linked={linked}: {} was left",
                    f.display()
                );
            }
            for unit in ["service", "timer"] {
                assert!(
                    std::fs::symlink_metadata(own.join(format!("{name}.{unit}"))).is_err(),
                    "linked={linked}: the file in the units directory was left"
                );
            }
            assert!(other.exists(), "a unit this tool did not write survives");
            assert!(other_own.exists(), "and so does its file");
        }
    }

    #[test]
    fn uninstall_leaves_a_masked_schedule_unit_alone_and_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let (config_path, manifest_path) =
            install_config_into(&valid_config(dir.path()), dir.path());
        let masked = units_dir(dir.path()).join("das-recovery-os-update-x.timer");
        std::os::unix::fs::symlink("/dev/null", &masked).unwrap();
        let systemctl = FakeSystemctl::new(&[]);

        uninstall_with(
            &config_path,
            &manifest_path,
            false,
            &units_dir(dir.path()),
            &|args| systemctl.run(args),
        )
        .unwrap();

        assert_eq!(
            std::fs::read_link(&masked).unwrap(),
            PathBuf::from("/dev/null")
        );
        assert_eq!(
            systemctl.calls(),
            UNINSTALL_UNIT_CALLS,
            "nothing asked of it"
        );
    }

    #[test]
    fn a_missing_unit_dir_is_silent_but_an_unreadable_one_is_a_warning() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let systemctl = FakeSystemctl::new(&[]);
        // Nothing to remove, nothing to say.
        let missing = dir.path().join("no-such-dir");
        let units = dir.path().join("no-such-units");
        assert_eq!(
            remove_schedule_units(
                &buttered_dasd::unit_links::UnitDirs {
                    systemd: &missing,
                    units: &units,
                },
                &|a| systemctl.run(a)
            ),
            Vec::<String>::new()
        );
        // A directory that cannot be listed may hide a schedule that would
        // start a VM session from a script that is gone: say so. Mode 000
        // stops no one as root, so there the case cannot be built.
        // SAFETY: geteuid() has no preconditions and cannot fail.
        if unsafe { libc::geteuid() } == 0 {
            eprintln!("skipped the unreadable-directory case: running as root");
            return;
        }
        let locked = dir.path().join("locked");
        std::fs::create_dir(&locked).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let unreadable = std::fs::read_dir(&locked).is_err();
        let warnings = remove_schedule_units(
            &buttered_dasd::unit_links::UnitDirs {
                systemd: &locked,
                units: &units,
            },
            &|a| systemctl.run(a),
        );
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(
            unreadable,
            "mode 000 did not stop this user listing the directory"
        );
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("could not list") && warnings[0].contains("LEFT BEHIND"),
            "{warnings:?}"
        );
        assert!(systemctl.calls().is_empty(), "{:?}", systemctl.calls());
    }

    #[test]
    fn a_schedule_pair_an_older_version_left_as_regular_files_becomes_links_on_install() {
        let dir = tempfile::tempdir().unwrap();
        let systemd = units_dir(dir.path());
        let own = dir.path().join("etc/das-backup-units");
        let name = "das-recovery-os-update-both";
        let pair = write_schedule_pair(dir.path(), name, false);
        std::fs::write(&pair[0], "[Service]\nExecStart=/x\n").unwrap();
        std::fs::write(&pair[1], "[Timer]\nOnCalendar=2026-01-01\n").unwrap();
        // Not ours to move: another project's unit, a masked schedule unit.
        let other = systemd.join("someone-elses.timer");
        std::fs::write(&other, "[Timer]\n").unwrap();
        let masked = systemd.join("das-recovery-os-update-masked.timer");
        std::os::unix::fs::symlink("/dev/null", &masked).unwrap();

        let (_, manifest_path) = install_into(dir.path());

        for (f, text) in [
            (&pair[0], "[Service]\nExecStart=/x\n"),
            (&pair[1], "[Timer]\nOnCalendar=2026-01-01\n"),
        ] {
            let file = own.join(f.file_name().unwrap());
            assert_eq!(std::fs::read_link(f).unwrap(), file, "systemd's name");
            assert_eq!(std::fs::read_to_string(&file).unwrap(), text);
            assert!(file.is_file() && !file.is_symlink());
        }
        // Not in the manifest: the helper's, not setup's.
        let manifest = manifest_lines(&manifest_path).join("\n");
        assert!(!manifest.contains("recovery-os-update"), "{manifest}");
        assert!(other.is_file() && !other.is_symlink());
        assert_eq!(
            std::fs::read_link(&masked).unwrap(),
            PathBuf::from("/dev/null"),
            "a unit that cannot be migrated is left as it is"
        );
        // Again: still the links, nothing changed.
        install_into(dir.path());
        assert_eq!(
            std::fs::read_link(&pair[1]).unwrap(),
            own.join(pair[1].file_name().unwrap())
        );
    }

    #[test]
    fn uninstall_still_removes_the_files_when_systemctl_fails() {
        // A unit that will not disable is a warning: refusing to remove the
        // files as well would leave the host half-installed with no way out.
        let dir = tempfile::tempdir().unwrap();
        let (config_path, manifest_path) =
            install_config_into(&valid_config(dir.path()), dir.path());
        let installed = manifest_lines(&manifest_path);
        let systemctl = FakeSystemctl::new(&["daemon-reload", "stop", "disable"]);

        uninstall_with(
            &config_path,
            &manifest_path,
            false,
            &units_dir(dir.path()),
            &|args| systemctl.run(args),
        )
        .unwrap();

        assert_eq!(systemctl.calls(), UNINSTALL_UNIT_CALLS);
        for entry in &installed {
            assert!(
                std::fs::symlink_metadata(entry).is_err(),
                "{entry} was left behind"
            );
        }
    }

    fn relay_config(port: u16) -> Config {
        // Valid, as an upgrade now requires (bd 31q); nothing here opens the
        // database the path names.
        let mut config = valid_config(Path::new("/nonexistent/das-test"));
        config.email.enabled = true;
        config.email.smtp_host = "127.0.0.1".to_string();
        config.email.smtp_port = port;
        config
    }

    #[test]
    fn relay_reachable_is_true_only_when_something_is_listening() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        assert!(relay_reachable(&relay_config(port)));

        // A port that is certainly closed and stays closed: the local end of
        // an established connection. Nothing listens on it, and while the
        // stream is alive no other process can be handed it to listen on — a
        // port that was merely released can be reused before the probe runs.
        let client = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let closed = client.local_addr().unwrap().port();
        assert_ne!(closed, port);
        assert!(!relay_reachable(&relay_config(closed)));
    }

    /// The upgrade saves only when the version moved or a migration ran.
    #[test]
    fn needs_save_is_a_moved_version_or_a_migration() {
        let ran = vec!["moved a key".to_string()];
        assert!(!needs_save("1.0", "1.0", &[]));
        assert!(needs_save("1.0", "1.1", &[]));
        assert!(needs_save("1.0", "1.0", &ran));
    }

    /// The relay warning is three lines, and only for email on with no relay.
    #[test]
    fn relay_warning_is_for_enabled_email_with_no_relay_only() {
        let mut config = relay_config(2525);
        config.email.enabled = true;
        let lines = relay_warning(&config, &|_| false);
        assert_eq!(lines.len(), 3, "{lines:?}");
        assert!(lines[0].contains("127.0.0.1:2525") || lines[0].contains(":2525"));
        assert!(relay_warning(&config, &|_| true).is_empty());
        config.email.enabled = false;
        assert!(relay_warning(&config, &|_| false).is_empty());
    }

    /// A config the renderer refuses is refused with its reason, and the
    /// legacy documents are not moved.
    #[test]
    fn judge_upgrade_refuses_a_bad_config_and_moves_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let (config_path, legacy, _) = legacy_docs_site(dir.path());
        let mut config = Config::load(&config_path).unwrap();
        config.sources[0].subvolumes[0].snapshot_name = Some("data/one".to_string());
        let (refused, moved) = judge_upgrade(&config, &config_path);
        assert!(refused.unwrap().contains("data/one"));
        assert!(moved.is_none());
        assert!(legacy.join("quick.md").exists());
    }

    /// A valid config with legacy documents is not refused, and the move is
    /// made and reported.
    #[test]
    fn judge_upgrade_makes_the_documents_move_for_a_valid_config() {
        let dir = tempfile::tempdir().unwrap();
        let (config_path, legacy, dest) = legacy_docs_site(dir.path());
        let config = Config::load(&config_path).unwrap();
        let (refused, moved) = judge_upgrade(&config, &config_path);
        assert_eq!(refused, None);
        assert_eq!(moved, Some((legacy.clone(), dest.clone())));
        assert!(dest.join("quick.md").exists() && !legacy.exists());
    }

    /// Run `prepare_upgrade`, returning its result and the lines it reported.
    fn run_prepare_upgrade(
        config_path: &Path,
        relay_up: bool,
    ) -> (Result<Config, String>, Vec<String>) {
        let mut lines = Vec::new();
        // A refusal reads as an error here; `upgrade_with` acts on it.
        let result = prepare_upgrade(config_path, &|_| relay_up, &mut |l| lines.push(l))
            .map_err(|e| e.to_string())
            .and_then(|p| match p.refused {
                None => Ok(p.config),
                Some(why) => Err(why),
            });
        (result, lines)
    }

    /// A config at `<root>/etc/das-backup/config.toml`, valid and saved, and
    /// its legacy documents directory `<root>/etc/das-backup/docs` holding
    /// `quick.md` — the layout before bd DAS-Backup-Manager-5237.6.
    fn legacy_docs_site(root: &Path) -> (PathBuf, PathBuf, PathBuf) {
        let etc = root.join("etc/das-backup");
        std::fs::create_dir_all(etc.join("docs")).unwrap();
        std::fs::write(etc.join("docs/quick.md"), b"filled in").unwrap();
        let config_path = etc.join("config.toml");
        let mut config = valid_config(root);
        config.email.enabled = false;
        config.save(&config_path).unwrap();
        (
            config_path,
            etc.join("docs"),
            root.join("etc/das-backup-docs"),
        )
    }

    /// A move that fails (here: the destination's parent is missing; across
    /// filesystems it is EXDEV) is a refusal like the others, not an error
    /// that ends the upgrade before it retires old units and restarts the
    /// helper; nothing is said as migrated or moved (bd 5237.13).
    #[test]
    fn a_documents_move_that_fails_is_a_refusal_and_says_nothing_was_migrated() {
        let dir = tempfile::tempdir().unwrap();
        let (config_path, legacy, _) = legacy_docs_site(dir.path());
        let mut config = Config::load(&config_path).unwrap();
        let dest = dir.path().join("no-such-parent/docs");
        config.recovery_os.local_docs_dir = Some(dest.to_string_lossy().into_owned());
        config.save(&config_path).unwrap();
        let before = std::fs::read(&config_path).unwrap();

        let mut lines = Vec::new();
        let prepared = prepare_upgrade(&config_path, &|_| true, &mut |l| lines.push(l))
            .unwrap_or_else(|e| panic!("ended by an error, not a refusal: {e}"));
        let why = prepared.refused.expect("refused");
        assert!(
            why.contains("cannot move") && why.contains("nothing was changed"),
            "{why}"
        );
        assert!(
            !lines
                .iter()
                .any(|l| l.starts_with("Migrating config:") || l.starts_with("Moved ")),
            "{lines:?}"
        );
        assert!(legacy.join("quick.md").exists());
        assert!(!dest.exists());
        assert_eq!(std::fs::read(&config_path).unwrap(), before);
    }

    /// The two lookups of the move refuse on an error that is not "no such
    /// file", and a destination that is a dangling link counts as there.
    #[test]
    fn a_documents_move_refuses_what_it_cannot_look_at_and_a_dangling_link() {
        let dir = tempfile::tempdir().unwrap();
        let (config_path, legacy, dest) = legacy_docs_site(dir.path());
        let config = Config::load(&config_path).unwrap();
        // The legacy path under a regular file: ENOTDIR, not NotFound.
        let under_a_file = config_path.join("config.toml");
        let why = plan_docs_move(&config, &under_a_file).unwrap_err();
        assert!(why.starts_with("cannot look at "), "{why}");
        // The destination under a regular file.
        let mut odd = Config::load(&config_path).unwrap();
        let file = dir.path().join("a-file");
        std::fs::write(&file, b"").unwrap();
        odd.recovery_os.local_docs_dir = Some(file.join("docs").to_string_lossy().into_owned());
        let why = plan_docs_move(&odd, &config_path).unwrap_err();
        assert!(why.starts_with("cannot look at "), "{why}");
        // A dangling link at the destination is something already there.
        std::os::unix::fs::symlink(dir.path().join("nowhere"), &dest).unwrap();
        let why = plan_docs_move(&config, &config_path).unwrap_err();
        assert!(why.contains("both exist"), "{why}");
        assert!(legacy.join("quick.md").exists());
    }

    /// `setup --upgrade` moves the documents out of the config's directory to
    /// the directory beside it, once, by one rename (bd 5237.6).
    #[test]
    fn an_upgrade_moves_the_local_documents_beside_the_config_directory() {
        let dir = tempfile::tempdir().unwrap();
        let (config_path, legacy, dest) = legacy_docs_site(dir.path());
        let (result, lines) = run_prepare_upgrade(&config_path, false);
        result.unwrap();
        assert_eq!(std::fs::read(dest.join("quick.md")).unwrap(), b"filled in");
        assert!(!legacy.exists());
        assert!(
            lines
                .iter()
                .any(|l| l.contains("Moved") && l.contains(&dest.display().to_string())),
            "{lines:?}"
        );
        // Once: a second upgrade finds nothing to move and says nothing of it.
        let (result, lines) = run_prepare_upgrade(&config_path, false);
        result.unwrap();
        assert!(!lines.iter().any(|l| l.contains("Moved")), "{lines:?}");
    }

    /// A destination already there, or a legacy path that is a link or not a
    /// directory, refuses the upgrade before anything is written: both paths
    /// and config.toml are left as they were.
    #[test]
    fn an_upgrade_refuses_a_documents_move_it_cannot_make_cleanly_and_changes_nothing() {
        for case in ["dest-exists", "legacy-is-a-link", "legacy-is-a-file"] {
            let dir = tempfile::tempdir().unwrap();
            let (config_path, legacy, dest) = legacy_docs_site(dir.path());
            let mut config = Config::load(&config_path).unwrap();
            config.general.version = "0.0.1".to_string();
            config.save(&config_path).unwrap();
            match case {
                "dest-exists" => std::fs::create_dir(&dest).unwrap(),
                "legacy-is-a-link" => {
                    std::fs::rename(&legacy, dir.path().join("elsewhere")).unwrap();
                    std::os::unix::fs::symlink(dir.path().join("elsewhere"), &legacy).unwrap();
                }
                "legacy-is-a-file" => {
                    std::fs::remove_dir_all(&legacy).unwrap();
                    std::fs::write(&legacy, b"x").unwrap();
                }
                _ => unreachable!(),
            }
            let before = std::fs::read(&config_path).unwrap();
            let (result, _) = run_prepare_upgrade(&config_path, false);
            let why = result.unwrap_err();
            assert!(why.contains(&legacy.display().to_string()), "{case}: {why}");
            assert_eq!(std::fs::read(&config_path).unwrap(), before, "{case}");
            assert!(std::fs::symlink_metadata(&legacy).is_ok(), "{case}");
            match case {
                "dest-exists" => {
                    assert!(legacy.join("quick.md").exists());
                    assert_eq!(std::fs::read_dir(&dest).unwrap().count(), 0);
                }
                _ => assert!(!dest.exists(), "{case}"),
            }
        }
    }

    /// Re-review of b62ddbc: a config the renderer refuses must leave
    /// config.toml byte for byte as it was — no version stamp, no migration.
    #[test]
    fn an_upgrade_the_renderer_refuses_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        let mut config = crate::setup::templates::tests::top_level_to_a_mirror();
        config.general.version = "0.0.1".to_string();
        config.email.enabled = false;
        config.save(&config_path).unwrap();
        let before = std::fs::read(&config_path).unwrap();

        let (result, _) = run_prepare_upgrade(&config_path, false);

        let why = result.unwrap_err();
        assert!(why.contains("recovery-a"), "{why}");
        assert_eq!(std::fs::read(&config_path).unwrap(), before);
    }

    /// An upgrade validates before it writes, as the nightly sync does: a
    /// config btrbk would refuse (a snapshot name holding '/') is refused,
    /// config.toml left byte for byte (bd DAS-Backup-Manager-31q, c0x item 1).
    #[test]
    fn an_upgrade_of_a_config_validate_rejects_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        let mut config = valid_config(dir.path());
        assert_eq!(config.validate(), Vec::<String>::new());
        config.sources[0].subvolumes[0].snapshot_name = Some("data/one".to_string());
        config.general.version = "0.0.1".to_string();
        config.email.enabled = false;
        config.save(&config_path).unwrap();
        let before = std::fs::read(&config_path).unwrap();

        let (result, _) = run_prepare_upgrade(&config_path, false);

        let why = result.unwrap_err();
        assert!(why.contains("data/one"), "{why}");
        assert_eq!(std::fs::read(&config_path).unwrap(), before);
    }

    #[test]
    fn upgrade_refuses_to_run_without_an_existing_config() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");

        let (result, lines) = run_prepare_upgrade(&config_path, true);

        assert_eq!(
            result.unwrap_err(),
            format!(
                "No config found at {}. Run 'btrdasd setup' first.",
                config_path.display()
            )
        );
        assert!(lines.is_empty());
        assert!(!config_path.exists(), "upgrade must not invent a config");
    }

    #[test]
    fn upgrade_stamps_an_older_config_with_this_version_and_saves_it() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        let mut config = valid_config(dir.path());
        config.general.version = "0.0.1".to_string();
        config.email.enabled = false;
        config.save(&config_path).unwrap();
        let this = buttered_dasd::VERSION;

        let (result, lines) = run_prepare_upgrade(&config_path, false);

        assert_eq!(result.unwrap().general.version, this);
        assert_eq!(
            lines,
            vec![format!("Updating config version: 0.0.1 -> {this}")]
        );
        assert_eq!(
            Config::load(&config_path).unwrap().general.version,
            this,
            "the new version must reach the file, not just the returned config"
        );
    }

    /// Hand-edited config text: a comment and a key this binary does not know
    /// prepended to what `config` saves to a fresh file (bd 28il).
    fn hand_edited(config: &Config, config_path: &Path) -> String {
        config.save(config_path).unwrap();
        let hand = format!(
            "# operator note\nfuture_top = \"kept\" # why\n{}",
            std::fs::read_to_string(config_path).unwrap()
        );
        std::fs::write(config_path, &hand).unwrap();
        hand
    }

    /// `setup --upgrade` stamps the version into config.toml by editing it:
    /// the operator's comments and keys a newer version wrote survive (bd
    /// DAS-Backup-Manager-28il).
    #[test]
    fn upgrade_stamps_the_version_and_keeps_unknown_keys_and_comments() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        let mut config = valid_config(dir.path());
        config.general.version = "0.0.1".to_string();
        config.email.enabled = false;
        hand_edited(&config, &config_path);

        let (result, _) = run_prepare_upgrade(&config_path, false);

        result.unwrap();
        let text = std::fs::read_to_string(&config_path).unwrap();
        assert!(
            text.starts_with("# operator note\nfuture_top = \"kept\" # why\n"),
            "{text}"
        );
        assert_eq!(
            Config::from_toml(&text).unwrap().general.version,
            buttered_dasd::VERSION
        );
    }

    /// The install step saves the wizard's config onto the existing file the
    /// same way.
    #[test]
    fn install_keeps_unknown_keys_and_comments_in_config_toml() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("etc/das-backup/config.toml");
        let manifest_path = dir.path().join("etc/das-backup/.manifest");
        std::fs::create_dir_all(config_path.parent().unwrap()).unwrap();
        let mut config = Config::default();
        hand_edited(&config, &config_path);
        config.schedule.incremental = "05:55".into();

        install_to_prefix(&config, dir.path(), &config_path, &manifest_path).unwrap();

        let text = std::fs::read_to_string(&config_path).unwrap();
        assert!(
            text.starts_with("# operator note\nfuture_top = \"kept\" # why\n"),
            "{text}"
        );
        assert_eq!(
            Config::from_toml(&text).unwrap().schedule.incremental,
            "05:55"
        );
    }

    #[test]
    fn upgrade_saves_a_migration_even_when_the_version_is_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        let mut config = relay_config(1025);
        config.email.enabled = false;
        config.save(&config_path).unwrap();

        let (result, lines) = run_prepare_upgrade(&config_path, false);

        assert_eq!(result.unwrap().email.smtp_port, 25);
        // The version did not change, so no version line is reported.
        assert_eq!(
            lines,
            vec![
                "Migrating config: [email] smtp_port 1025 -> 25 \
                 (Protonmail Bridge -> local mail relay)"
                    .to_string()
            ]
        );
        assert_eq!(Config::load(&config_path).unwrap().email.smtp_port, 25);
    }

    #[test]
    fn upgrade_leaves_a_current_config_file_untouched() {
        // Nothing changed, so the operator's file is not rewritten: a save
        // would re-serialize it and drop everything that is not a setting.
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        let mut config = valid_config(dir.path());
        config.email.enabled = false;
        config.save(&config_path).unwrap();
        let mut on_disk = std::fs::read_to_string(&config_path).unwrap();
        on_disk.push_str("\n# operator note that a rewrite would drop\n");
        std::fs::write(&config_path, &on_disk).unwrap();

        let (result, lines) = run_prepare_upgrade(&config_path, false);

        result.unwrap();
        assert_eq!(lines, Vec::<String>::new());
        assert_eq!(std::fs::read_to_string(&config_path).unwrap(), on_disk);
    }

    #[test]
    fn upgrade_warns_about_the_relay_only_when_email_is_enabled_and_it_is_down() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        let warning = vec![
            "Warning: email is enabled but nothing is listening on 127.0.0.1:2525".to_string(),
            "  Reports will be saved to disk but not delivered.".to_string(),
            "  Check the local mail relay: systemctl status postfix".to_string(),
        ];

        for (enabled, relay_up, expected) in [
            (true, false, warning.clone()),
            (true, true, Vec::new()),
            // Email off: an unreachable relay is nobody's problem.
            (false, false, Vec::new()),
            (false, true, Vec::new()),
        ] {
            let mut config = relay_config(2525);
            config.email.enabled = enabled;
            config.save(&config_path).unwrap();

            let (result, lines) = run_prepare_upgrade(&config_path, relay_up);

            // A warning, never a failure: the upgrade goes ahead either way.
            result.unwrap();
            assert_eq!(lines, expected, "enabled={enabled} relay_up={relay_up}");
        }
    }

    // -----------------------------------------------------------------
    // bd DAS-Backup-Manager-6wt — an upgrade restarts the D-Bus helper
    // -----------------------------------------------------------------

    use crate::setup::config::InitSystem;

    /// What one `restart_helper` run did.
    struct Restarted {
        result: Result<HelperRestart, String>,
        lines: Vec<String>,
        /// Each systemctl call.
        calls: Vec<String>,
    }

    /// Run `restart_helper` under setup's locks, taken on scratch files, with
    /// the unit in `state` (`Err`: unreadable) and systemctl answering
    /// `systemctl`.
    fn run_restart_helper(
        init: InitSystem,
        state: Result<&str, &str>,
        systemctl: Result<(), &str>,
    ) -> Restarted {
        run_restart_helper_on(init, state, Ok("no"), &|_| {
            systemctl.map_err(str::to_string)
        })
    }

    /// [`run_restart_helper`], with the unit's `RefuseManualStop` reading
    /// `refuses` and systemctl answering each call by its arguments.
    fn run_restart_helper_on(
        init: InitSystem,
        state: Result<&str, &str>,
        refuses: Result<&str, &str>,
        answer: &dyn Fn(&str) -> Result<(), String>,
    ) -> Restarted {
        let locks = ScratchLocks::new();
        let held = match take_setup_locks(&locks.site, UPGRADE_JOB).unwrap() {
            SetupLockAttempt::Taken(held) => held,
            SetupLockAttempt::Busy(why) => panic!("both scratch locks are free: {why}"),
        };
        let mut config = Config::default();
        config.init.system = init;
        let calls = std::cell::RefCell::new(Vec::new());
        let active_state = || state.map(str::to_string).map_err(str::to_string);
        let refuses_manual_stop = || refuses.map(str::to_string).map_err(str::to_string);
        let run = |args: &[&str]| {
            let call = args.join(" ");
            let answered = answer(&call);
            calls.borrow_mut().push(call);
            answered
        };
        let mut lines = Vec::new();
        let result = restart_helper(
            &config,
            &HelperHost {
                active_state: &active_state,
                refuses_manual_stop: &refuses_manual_stop,
                systemctl: &run,
            },
            &held,
            &mut |l| lines.push(l),
        );
        Restarted {
            result,
            lines,
            calls: calls.into_inner(),
        }
    }

    const RESTARTED: &str = "Restarted btrdasd-helper.service: the D-Bus helper now runs the \
                             binary just installed.";

    #[test]
    fn a_running_helper_is_restarted() {
        for state in ["active", "activating", "reloading", "active\n"] {
            let r = run_restart_helper(InitSystem::Systemd, Ok(state), Ok(()));
            assert_eq!(r.result, Ok(HelperRestart::Done), "{state:?}");
            assert_eq!(
                r.calls,
                vec!["try-restart btrdasd-helper.service"],
                "{state:?}"
            );
            assert_eq!(r.lines, vec![RESTARTED.to_string()], "{state:?}");
        }
    }

    #[test]
    fn a_restart_that_fails_or_does_not_return_is_an_error() {
        let not_restarted = Err("btrdasd-helper.service was not restarted — see above".to_string());
        for e in [
            "systemctl try-restart btrdasd-helper.service exited with exit status: 1",
            "systemctl try-restart btrdasd-helper.service did not return within 300 s",
        ] {
            let r = run_restart_helper(InitSystem::Systemd, Ok("active"), Err(e));
            assert_eq!(r.result, not_restarted, "{e}");
            assert_eq!(r.calls, vec!["try-restart btrdasd-helper.service"], "{e}");
            assert_eq!(
                r.lines,
                vec![format!(
                    "ERROR: could not restart btrdasd-helper.service ({e}). The running helper \
                     may be the old binary, and the GUI history fails on a run whose snapshot \
                     counts are unknown. See systemctl status btrdasd-helper.service and \
                     journalctl -u btrdasd-helper.service, then run: sudo systemctl restart \
                     btrdasd-helper.service"
                )]
            );
        }
    }

    // bd DAS-Backup-Manager-sp78.15 — a unit that refuses a manual stop

    const REFUSED: &str = "systemctl try-restart btrdasd-helper.service exited with exit status: 4";

    #[test]
    fn a_helper_whose_unit_refuses_a_stop_is_restarted_by_signal() {
        let r = run_restart_helper_on(InitSystem::Systemd, Ok("active"), Ok("yes\n"), &|call| {
            if call.starts_with("try-restart") {
                Err(REFUSED.to_string())
            } else {
                Ok(())
            }
        });
        assert_eq!(r.result, Ok(HelperRestart::Done));
        assert_eq!(
            r.calls,
            vec![
                "try-restart btrdasd-helper.service",
                "kill --wait btrdasd-helper.service",
                "start btrdasd-helper.service",
            ]
        );
        assert_eq!(
            r.lines,
            vec![
                "Restarted btrdasd-helper.service by signal: the unit refuses a manual stop \
                 (RefuseManualStop=yes), so the old helper was sent SIGTERM and the unit started \
                 again. The D-Bus helper now runs the binary just installed."
                    .to_string()
            ]
        );
    }

    #[test]
    fn a_refused_restart_is_signalled_only_when_the_unit_says_it_refuses_stops() {
        // A unit that does not refuse stops, or whose setting cannot be read,
        // is never signalled: the refusal is some other failure.
        for refuses in [Ok("no"), Err("systemctl could not be run")] {
            let r = run_restart_helper_on(InitSystem::Systemd, Ok("active"), refuses, &|call| {
                if call.starts_with("try-restart") {
                    Err(REFUSED.to_string())
                } else {
                    Ok(())
                }
            });
            assert!(r.result.is_err(), "{refuses:?}");
            assert_eq!(
                r.calls,
                vec!["try-restart btrdasd-helper.service"],
                "{refuses:?}"
            );
        }
    }

    #[test]
    fn a_signal_restart_that_fails_is_an_error_and_starts_nothing_after_a_failed_kill() {
        for (failing, calls) in [
            (
                "kill --wait btrdasd-helper.service",
                vec![
                    "try-restart btrdasd-helper.service",
                    "kill --wait btrdasd-helper.service",
                ],
            ),
            (
                "start btrdasd-helper.service",
                vec![
                    "try-restart btrdasd-helper.service",
                    "kill --wait btrdasd-helper.service",
                    "start btrdasd-helper.service",
                ],
            ),
        ] {
            let r = run_restart_helper_on(InitSystem::Systemd, Ok("active"), Ok("yes"), &|call| {
                if call.starts_with("try-restart") {
                    Err(REFUSED.to_string())
                } else if call == failing {
                    Err("did not return within 300 s".to_string())
                } else {
                    Ok(())
                }
            });
            assert_eq!(
                r.result,
                Err("btrdasd-helper.service was not restarted — see above".to_string()),
                "{failing}"
            );
            assert_eq!(r.calls, calls, "{failing}");
            assert_eq!(r.lines.len(), 1, "{failing}");
            assert!(
                r.lines[0].starts_with(
                    "ERROR: could not restart btrdasd-helper.service: the unit refuses a manual \
                     stop"
                ) && r.lines[0].contains("(did not return within 300 s)"),
                "{failing}: {}",
                r.lines[0]
            );
        }
    }

    #[test]
    fn a_helper_that_is_not_running_is_left_for_dbus_to_start() {
        for state in ["inactive", "failed"] {
            let r = run_restart_helper(InitSystem::Systemd, Ok(state), Ok(()));
            assert_eq!(r.result, Ok(HelperRestart::Done), "{state}");
            assert_eq!(r.calls, Vec::<String>::new(), "{state}");
            assert_eq!(
                r.lines,
                vec![format!(
                    "btrdasd-helper.service is {state}: nothing to restart — D-Bus starts the \
                     helper from the new binary when it is next needed."
                )]
            );
        }
    }

    #[test]
    fn not_knowing_whether_the_helper_runs_is_an_error_and_restarts_nothing() {
        let r = run_restart_helper(
            InitSystem::Systemd,
            Err("systemctl could not be run: No such file or directory"),
            Ok(()),
        );
        assert_eq!(
            r.result,
            Err("btrdasd-helper.service was not restarted — see above".to_string())
        );
        assert_eq!(r.calls, Vec::<String>::new());
        assert_eq!(
            r.lines,
            vec![
                "ERROR: cannot tell whether btrdasd-helper.service is running (systemctl could \
                 not be run: No such file or directory) — not restarted. If it is running, \
                 restart it when no backup or restore job is: sudo systemctl try-restart \
                 btrdasd-helper.service"
                    .to_string()
            ]
        );
    }

    #[test]
    fn without_systemd_the_restart_is_deferred_to_the_operator() {
        for init in [InitSystem::Sysvinit, InitSystem::Openrc] {
            let r = run_restart_helper(init.clone(), Ok("active"), Ok(()));
            assert_eq!(r.result, Ok(HelperRestart::Deferred), "{init:?}");
            assert_eq!(r.calls, Vec::<String>::new(), "{init:?}");
            assert_eq!(
                r.lines,
                vec![format!(
                    "The D-Bus helper is not a systemd unit on this init system: if \
                     btrdasd-helper is running, restart it — it keeps running the binary it \
                     started with, and one older than {} cannot read a run whose snapshot \
                     counts are unknown.",
                    buttered_dasd::VERSION
                )]
            );
        }
    }

    #[test]
    fn the_exit_status_says_done_restart_left_to_the_operator_or_refused() {
        assert_eq!(exit_status(SetupOutcome::Done), 0);
        assert_eq!(exit_status(SetupOutcome::RestartDeferred), 3);
        assert_eq!(exit_status(SetupOutcome::Refused), 75);
        assert_eq!(UPGRADE_RESTART_DEFERRED_EXIT, 3);
        // EX_TEMPFAIL, as `walk` and `restore --no-wait` exit on a held lock.
        assert_eq!(SETUP_REFUSED_EXIT, 75);
        assert_eq!(
            SETUP_REFUSED_EXIT,
            buttered_dasd::maintenance::DEFERRED_EXIT_CODE
        );
    }

    /// The command lines of this process's own live children, NUL-joined as
    /// `/proc` keeps them. Only its own: another test run on the host — a
    /// parallel mutation run, a second CI job — may be running the very same
    /// command at that moment.
    fn process_command_lines() -> Vec<String> {
        let me = std::process::id();
        std::fs::read_dir("/proc")
            .unwrap()
            .filter_map(|e| {
                let dir = e.ok()?.path();
                // The parent pid is the field after the state, read after the
                // last `)`: the command name may hold spaces and parentheses.
                let stat = std::fs::read_to_string(dir.join("stat")).ok()?;
                let ppid: u32 = stat
                    .rsplit_once(')')?
                    .1
                    .split_whitespace()
                    .nth(1)?
                    .parse()
                    .ok()?;
                (ppid == me).then(|| std::fs::read(dir.join("cmdline")).ok())?
            })
            .map(|b| String::from_utf8_lossy(&b).into_owned())
            .collect()
    }

    #[test]
    fn a_bounded_command_reports_its_status_or_that_it_did_not_return() {
        assert_eq!(
            command_status_within("true", &[], Duration::from_secs(5)),
            Ok(())
        );
        assert_eq!(
            command_status_within("sh", &["-c", "exit 3"], Duration::from_secs(5)),
            Err("sh -c exit 3 exited with exit status: 3".to_string())
        );
        // Its stderr is the error's, not the terminal's: systemctl's own
        // "Operation refused" used to print above the line saying the
        // fallback restart worked (bd DAS-Backup-Manager-sp78.16).
        assert_eq!(
            command_status_within(
                "sh",
                &["-c", "echo '  Operation refused  ' >&2; exit 4"],
                Duration::from_secs(5)
            ),
            Err(
                "sh -c echo '  Operation refused  ' >&2; exit 4 exited with exit status: 4: Operation refused"
                    .to_string()
            )
        );
        let err = command_status_within("/nonexistent/6wt-command", &[], Duration::from_secs(5))
            .unwrap_err();
        assert!(
            err.starts_with("/nonexistent/6wt-command could not be run: "),
            "{err}"
        );

        // Still running at the limit: killed and reaped, reported as not
        // having returned — within moments of the limit, not when it would
        // have ended. A distinctive duration finds it in /proc.
        let started = std::time::Instant::now();
        assert_eq!(
            command_status_within("sleep", &["6.0613"], Duration::from_secs(1)),
            Err("sleep 6.0613 did not return within 1 s".to_string())
        );
        let took = started.elapsed();
        assert!(
            took >= Duration::from_secs(1),
            "returned before the limit: {took:?}"
        );
        assert!(
            took < Duration::from_secs(4),
            "waited past the limit: {took:?}"
        );
        assert!(
            !process_command_lines()
                .iter()
                .any(|c| c == "sleep\u{0}6.0613\u{0}"),
            "the command must not be left running"
        );
    }

    // -----------------------------------------------------------------
    // bd DAS-Backup-Manager-6wt fix round 3 — setup writes nothing while a
    // backup or a maintenance job runs: it takes both locks before its
    // first write, holds them to the end, and lets them go on every path
    // -----------------------------------------------------------------

    use std::collections::{BTreeMap, BTreeSet};
    use std::time::SystemTime;

    /// Scratch stand-ins for the three locks setup takes, in a directory of
    /// their own, so they are never part of a tree a test compares.
    struct ScratchLocks {
        _dir: tempfile::TempDir,
        site: SetupLockSite,
    }

    impl ScratchLocks {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let site = SetupLockSite {
                backup: dir.path().join("das-backup.lock"),
                scrub: dir.path().join("das-scrub.lock"),
                maintenance: dir.path().join("das-maintenance.lock"),
            };
            Self { _dir: dir, site }
        }

        /// The backup singleton, held as `backup-run.sh` holds it: no record.
        fn hold_backup(&self) -> FileLock {
            FileLock::try_acquire(&self.site.backup)
                .unwrap()
                .expect("the scratch singleton is free")
        }

        /// The scrub singleton alone, as a scrub pass holds it while it waits
        /// for the maintenance lock: no record.
        fn hold_scrub_pass(&self) -> FileLock {
            FileLock::try_acquire(&self.site.scrub)
                .unwrap()
                .expect("the scratch scrub singleton is free")
        }

        /// Whether a scrub pass asking for its singleton now would find it
        /// `held` or `free`.
        fn scrub_state(&self) -> &'static str {
            match FileLock::try_acquire(&self.site.scrub).unwrap() {
                Some(_) => "free",
                None => "held",
            }
        }

        /// The maintenance lock, held as a scrub holds it, record and all.
        fn hold_maintenance(&self) -> MaintenanceHeld {
            MaintenanceHeld::try_acquire_at(&self.site.maintenance, "btrdasd scrub run")
                .unwrap()
                .expect("the scratch maintenance lock is free")
        }

        /// What a job asking for each lock at this moment would find.
        fn state(&self) -> String {
            let found = |path: &Path| match FileLock::try_acquire(path).unwrap() {
                Some(_) => "free",
                None => "held",
            };
            format!(
                "backup {}, maintenance {}",
                found(&self.site.backup),
                found(&self.site.maintenance)
            )
        }

        /// The maintenance lock's record, as a job that finds it held reads it.
        fn record(&self) -> String {
            std::fs::read_to_string(&self.site.maintenance).unwrap_or_default()
        }
    }

    /// Every file under a directory, with its bytes and modification time.
    type Tree = BTreeMap<PathBuf, (Vec<u8>, SystemTime)>;

    fn tree(dir: &Path) -> Tree {
        walkdir::WalkDir::new(dir)
            .into_iter()
            .map(Result::unwrap)
            .filter(|entry| entry.file_type().is_file())
            .map(|entry| {
                let modified = entry.metadata().unwrap().modified().unwrap();
                let path = entry.into_path();
                let bytes = std::fs::read(&path).unwrap();
                (path, (bytes, modified))
            })
            .collect()
    }

    /// 2001-09-09: a file still dated so has not been rewritten since.
    fn long_ago() -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000)
    }

    /// Date every file under `dir` [`long_ago`], so that a rewrite shows even
    /// when it puts the same bytes back.
    fn date_back(dir: &Path) {
        for path in tree(dir).keys() {
            std::fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(long_ago())
                .unwrap();
        }
    }

    /// Every path whose bytes or modification time differ between the two
    /// trees, or that is in only one of them.
    fn changed(before: &Tree, after: &Tree) -> Vec<PathBuf> {
        before
            .keys()
            .chain(after.keys())
            .filter(|path| before.get(*path) != after.get(*path))
            .cloned()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    /// Who, besides setup, holds a lock as it starts.
    #[derive(Clone, Copy, Debug, Default, PartialEq)]
    enum Holding {
        #[default]
        Nobody,
        /// A backup: the singleton, as `backup-run.sh` holds it.
        Backup,
        /// A scrub: the maintenance lock, with its record.
        Maintenance,
        /// A scrub pass that holds only its singleton: waiting for the
        /// maintenance lock (or, from su1b.2 A5, yielded to a backup).
        ScrubPass,
    }

    /// How [`upgrade_installed_tree`] sets the host up.
    #[derive(Default)]
    struct UpgradeCase<'a> {
        holding: Holding,
        /// `None`: systemd.
        init: Option<InitSystem>,
        /// Regenerating fails, after writing, as a failed timer enable does.
        install_fails: bool,
        /// Removing what older versions installed fails with this.
        retire_fails: Option<&'a str>,
        /// Every `systemctl` call fails with this.
        systemctl_fails: Option<&'a str>,
        /// Lock paths to use instead of the scratch ones.
        site: Option<SetupLockSite>,
        /// The installed config is then edited by hand so the renderer
        /// refuses it (a mirror target, and the top level in the source that
        /// sends everywhere), with a pending migration (smtp_port 1025).
        widen_top_level: bool,
    }

    /// What one `upgrade_with` run on an installed tree did.
    struct UpgradeRun {
        outcome: Result<SetupOutcome, String>,
        /// What it said on stdout, and on stderr.
        lines: Vec<String>,
        warnings: Vec<String>,
        /// Each step that writes or restarts, in order, with the locks as a
        /// job asking for them at that moment would have found them. The
        /// relay probe runs right after the config is written.
        steps: Vec<String>,
        /// Every file the run rewrote, created or removed.
        changed: Vec<PathBuf>,
        /// The installed config, once it returned.
        config: Config,
        /// Whether the maintenance lock file exists once it returned: setup
        /// creates it the moment it opens it.
        maintenance_opened: bool,
        /// The locks, and the maintenance lock's record, once it returned —
        /// the other holder, if any, still holding its own.
        locks_after: String,
        record_after: String,
        maintenance_lock: PathBuf,
        backup_lock: PathBuf,
    }

    /// Run `upgrade_with` on the tree an older release installed — the config
    /// stamped 0.0.1, so the upgrade has something to write, and every file
    /// dated [`long_ago`] — with email on, the helper running, and the host
    /// as `case` says.
    fn upgrade_installed_tree(case: UpgradeCase) -> UpgradeRun {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path();
        let mut config = valid_config(base);
        config.general.version = "0.0.1".to_string();
        config.email.enabled = true;
        config.init.system = case.init.clone().unwrap_or(InitSystem::Systemd);
        let (config_path, manifest_path) = install_config_into(&config, base);
        if case.widen_top_level {
            let mut widened = Config::load(&config_path).unwrap();
            let mut mirror = exposure_target("rec", &["DEF456"], None);
            mirror.role = TargetRole::Mirror;
            widened.targets.push(mirror);
            widened.sources[0].subvolumes.push(SubvolConfig {
                name: buttered_dasd::adopt::TOP_LEVEL.into(),
                snapshot_name: Some("test-toplevel".into()),
                ..Default::default()
            });
            widened.email.smtp_port = 1025;
            widened.save(&config_path).unwrap();
        }
        date_back(base);
        let before = tree(base);

        let locks = ScratchLocks::new();
        let site = case.site.as_ref().unwrap_or(&locks.site);
        let _backup = (case.holding == Holding::Backup).then(|| locks.hold_backup());
        let _scrub = (case.holding == Holding::Maintenance).then(|| locks.hold_maintenance());
        let _pass = (case.holding == Holding::ScrubPass).then(|| locks.hold_scrub_pass());

        // Each step notes the locks and the maintenance lock's record, then
        // leaves its own mark in that record. The next step finding the mark
        // proves the lock was not let go and taken again in between: letting
        // go empties the record, and taking it writes setup's own.
        let steps = std::cell::RefCell::new(Vec::new());
        let step = |name: &str| {
            steps.borrow_mut().push(format!(
                "{name} ({}; record: {})",
                locks.state(),
                locks.record().trim_end()
            ));
            if locks.site.maintenance.exists() {
                std::fs::write(&locks.site.maintenance, format!("mark of {name}\n")).unwrap();
            }
        };
        let relay_up = |_: &Config| {
            step("relay probe");
            true
        };
        let retire = |say: &mut dyn FnMut(String)| {
            step("retire");
            say("retire said this".to_string());
            case.retire_fails.map_or(Ok(()), |e| Err(e.to_string()))
        };
        let install = |config: &Config, _: &SetupLocks| -> Result<(), Box<dyn std::error::Error>> {
            step("install");
            install_to_prefix(config, base, &config_path, &manifest_path)?;
            if case.install_fails {
                return Err("1 systemd unit operation(s) failed".into());
            }
            Ok(())
        };
        let active_state = || Ok("active".to_string());
        let systemctl = |args: &[&str]| {
            step(&format!("systemctl {}", args.join(" ")));
            case.systemctl_fails.map_or(Ok(()), |e| Err(e.to_string()))
        };
        let mut lines = Vec::new();
        let mut warnings = Vec::new();
        let outcome = upgrade_with(
            site,
            &config_path,
            &UpgradeHost {
                relay_up: &relay_up,
                retire: &retire,
                install: &install,
                helper: HelperHost {
                    active_state: &active_state,
                    refuses_manual_stop: &|| Ok("no".to_string()),
                    systemctl: &systemctl,
                },
            },
            &mut |line| lines.push(line),
            &mut |line| warnings.push(line),
        )
        .map_err(|e| e.to_string());
        let maintenance_opened = locks.site.maintenance.exists();
        UpgradeRun {
            outcome,
            lines,
            warnings,
            steps: steps.into_inner(),
            changed: changed(&before, &tree(base)),
            config: Config::load(&config_path).unwrap(),
            maintenance_opened,
            locks_after: locks.state(),
            record_after: locks.record(),
            maintenance_lock: locks.site.maintenance.clone(),
            backup_lock: locks.site.backup.clone(),
        }
    }

    const BOTH_HELD: &str = "backup held, maintenance held";
    const BOTH_FREE: &str = "backup free, maintenance free";

    /// The steps of an upgrade that wrote, and restarted when `restart`, all
    /// under one unbroken hold of both locks: the first finds setup's record,
    /// each later one the mark the step before it left.
    fn steps_under_both_locks(restart: bool) -> Vec<String> {
        let mut steps = vec![
            format!(
                "relay probe ({BOTH_HELD}; record: btrdasd setup --upgrade pid {})",
                std::process::id()
            ),
            format!("retire ({BOTH_HELD}; record: mark of relay probe)"),
            format!("install ({BOTH_HELD}; record: mark of retire)"),
        ];
        if restart {
            steps.push(format!(
                "systemctl try-restart btrdasd-helper.service ({BOTH_HELD}; record: mark of \
                 install)"
            ));
        }
        steps
    }

    #[test]
    fn an_upgrade_writes_nothing_and_exits_75_while_a_backup_holds_its_lock() {
        let run = upgrade_installed_tree(UpgradeCase {
            holding: Holding::Backup,
            ..Default::default()
        });

        assert_eq!(run.outcome, Ok(SetupOutcome::Refused));
        assert_eq!(exit_status(SetupOutcome::Refused), 75);
        assert_eq!(
            run.changed,
            Vec::<PathBuf>::new(),
            "not one file's bytes or modification time may change"
        );
        assert_eq!(run.config.general.version, "0.0.1");
        assert_eq!(
            run.steps,
            Vec::<String>::new(),
            "nothing written or restarted"
        );
        assert!(
            !run.maintenance_opened,
            "the maintenance lock is not even opened while the singleton is held"
        );
        assert_eq!(
            run.locks_after, "backup held, maintenance free",
            "the backup keeps its lock, and setup holds nothing"
        );
        assert_eq!(run.lines, Vec::<String>::new(), "a refusal goes to stderr");
        assert_eq!(
            run.warnings,
            vec![format!(
                "Refused, nothing written or removed: {} is held by an unknown holder, so a \
                 backup, another btrdasd setup or a configuration edit is running. A running \
                 backup reads the scripts and btrbk.conf that setup rewrites. Run setup again \
                 once it has finished (exit 75).",
                run.backup_lock.display()
            )]
        );
    }

    #[test]
    fn an_upgrade_writes_nothing_and_exits_75_while_a_job_holds_the_maintenance_lock() {
        let run = upgrade_installed_tree(UpgradeCase {
            holding: Holding::Maintenance,
            ..Default::default()
        });

        assert_eq!(run.outcome, Ok(SetupOutcome::Refused));
        assert_eq!(exit_status(SetupOutcome::Refused), 75);
        assert_eq!(run.changed, Vec::<PathBuf>::new());
        assert_eq!(run.config.general.version, "0.0.1");
        assert_eq!(run.steps, Vec::<String>::new());
        assert_eq!(
            run.locks_after, "backup free, maintenance held",
            "setup lets the singleton go again; the scrub keeps its lock"
        );
        let pid = std::process::id();
        assert_eq!(
            run.record_after,
            format!("btrdasd scrub run pid {pid}\n"),
            "the holder's record is left as it was"
        );
        assert_eq!(run.lines, Vec::<String>::new(), "a refusal goes to stderr");
        assert_eq!(
            run.warnings,
            vec![format!(
                "Refused, nothing written or removed: the DAS maintenance lock {} is held by \
                 btrdasd scrub run pid {pid}. Run setup again once that job has finished \
                 (exit 75).",
                run.maintenance_lock.display()
            )]
        );
    }

    #[test]
    fn an_upgrade_writes_nothing_and_exits_75_while_a_scrub_pass_is_alive() {
        let run = upgrade_installed_tree(UpgradeCase {
            holding: Holding::ScrubPass,
            ..Default::default()
        });

        assert_eq!(run.outcome, Ok(SetupOutcome::Refused));
        assert_eq!(run.changed, Vec::<PathBuf>::new());
        assert_eq!(run.config.general.version, "0.0.1");
        assert_eq!(
            run.steps,
            Vec::<String>::new(),
            "nothing written or restarted"
        );
        assert!(
            !run.maintenance_opened,
            "the maintenance lock is not opened"
        );
        assert_eq!(run.locks_after, BOTH_FREE, "setup holds nothing");
        assert_eq!(run.warnings.len(), 1, "{:?}", run.warnings);
        assert!(
            run.warnings[0]
                .starts_with("Refused, nothing written or removed: the scrub singleton "),
            "{:?}",
            run.warnings
        );
    }

    #[test]
    fn an_upgrade_holds_both_locks_through_every_write_and_the_restart_then_lets_go() {
        let run = upgrade_installed_tree(UpgradeCase::default());

        assert_eq!(run.outcome, Ok(SetupOutcome::Done));
        assert_eq!(exit_status(SetupOutcome::Done), 0);
        assert_eq!(run.warnings, Vec::<String>::new());
        assert_eq!(run.steps, steps_under_both_locks(true));
        assert_eq!(run.locks_after, BOTH_FREE);
        assert_eq!(
            run.record_after, "",
            "the record is emptied before letting go"
        );
        // Written: the config is stamped with this version, and the files
        // the install owns were rewritten.
        let this = buttered_dasd::VERSION;
        assert_eq!(run.config.general.version, this);
        for written in ["etc/das-backup/config.toml", "lib/das-backup/backup-run.sh"] {
            assert!(
                run.changed.iter().any(|p| p.ends_with(written)),
                "{written} not rewritten: {:?}",
                run.changed
            );
        }
        assert_eq!(
            run.lines.first(),
            Some(&format!("Updating config version: 0.0.1 -> {this}"))
        );
        assert!(
            run.lines.contains(&RESTARTED.to_string()),
            "{:?}",
            run.lines
        );
        assert_eq!(run.lines.last(), Some(&"Upgrade complete.".to_string()));
    }

    #[test]
    fn every_way_an_upgrade_fails_after_taking_the_locks_lets_both_go() {
        let not_restarted = "btrdasd-helper.service was not restarted — see above";
        for (install_fails, systemctl_fails, error) in [
            // The helper is restarted even when regenerating failed.
            (true, None, "1 systemd unit operation(s) failed"),
            (
                false,
                Some("systemctl try-restart btrdasd-helper.service exited with exit status: 1"),
                not_restarted,
            ),
            (
                false,
                Some("systemctl try-restart btrdasd-helper.service did not return within 300 s"),
                not_restarted,
            ),
        ] {
            let run = upgrade_installed_tree(UpgradeCase {
                install_fails,
                systemctl_fails,
                ..Default::default()
            });

            assert_eq!(run.outcome, Err(error.to_string()));
            assert_eq!(run.steps, steps_under_both_locks(true), "{error}");
            assert_eq!(run.locks_after, BOTH_FREE, "{error}");
            assert_eq!(run.record_after, "", "{error}");
            assert!(
                !run.lines.contains(&"Upgrade complete.".to_string()),
                "{error}: {:?}",
                run.lines
            );
        }
    }

    #[test]
    fn a_retired_unit_that_cannot_be_removed_fails_the_upgrade_only_after_everything_else() {
        // bd DAS-Backup-Manager-7rf: a backup unit an older version installed
        // that cannot be removed must not cost the regenerated files or the
        // helper's restart — and must not be passed over either.
        let error = "1 backup unit(s) an older version installed could not be checked or \
                     removed: cannot remove /usr/lib/systemd/system/das-backup.timer";
        let run = upgrade_installed_tree(UpgradeCase {
            retire_fails: Some(error),
            ..Default::default()
        });

        assert_eq!(run.outcome, Err(error.to_string()));
        assert_eq!(
            run.steps,
            steps_under_both_locks(true),
            "removed first, then the rest"
        );
        assert!(
            run.changed
                .iter()
                .any(|p| p.ends_with("lib/das-backup/backup-run.sh")),
            "regenerated all the same: {:?}",
            run.changed
        );
        assert!(
            run.lines.contains(&RESTARTED.to_string()),
            "{:?}",
            run.lines
        );
        assert!(
            run.lines.contains(&"retire said this".to_string()),
            "what the removal says reaches stdout: {:?}",
            run.lines
        );
        assert!(!run.lines.contains(&"Upgrade complete.".to_string()));
        assert_eq!(run.locks_after, BOTH_FREE);
        assert_eq!(run.record_after, "");

        // Regenerating failing too: its error is the one returned, and the
        // removal's was said all the same.
        let run = upgrade_installed_tree(UpgradeCase {
            retire_fails: Some(error),
            install_fails: true,
            ..Default::default()
        });
        assert_eq!(
            run.outcome,
            Err("1 systemd unit operation(s) failed".to_string())
        );
        assert!(run.lines.contains(&"retire said this".to_string()));
    }

    /// Review of 8197528: an upgrade the btrbk.conf renderer refuses (bd xtnq)
    /// saves nothing and writes no generated file, yet still removes the old
    /// units and restarts the helper onto the new binary, as a failed
    /// regeneration does; then it fails, with the refusal. A pending
    /// migration is said as pending, never as done.
    #[test]
    fn a_refused_upgrade_changes_no_file_but_still_retires_and_restarts_the_helper() {
        let run = upgrade_installed_tree(UpgradeCase {
            widen_top_level: true,
            ..Default::default()
        });
        let why = run.outcome.as_ref().unwrap_err().clone();
        assert!(why.contains("'rec'") && why.contains("top level"), "{why}");
        let started = |prefix: &str| run.steps.iter().any(|s| s.starts_with(prefix));
        assert!(started("retire ("), "{:?}", run.steps);
        assert!(
            started("systemctl try-restart btrdasd-helper.service"),
            "{:?}",
            run.steps
        );
        assert!(!started("install ("), "{:?}", run.steps);
        assert!(run.changed.is_empty(), "{:?}", run.changed);
        assert_eq!(run.config.general.version, "0.0.1");
        assert_eq!(run.config.email.smtp_port, 1025);
        assert!(
            !run.lines.iter().any(|l| l.starts_with("Migrating config:")
                || l.starts_with("Updating config version")
                || l == "Upgrade complete."),
            "{:?}",
            run.lines
        );
        assert!(
            run.lines
                .iter()
                .any(|l| l.starts_with("Migration pending, not saved")
                    && l.contains("smtp_port 1025 -> 25")),
            "{:?}",
            run.lines
        );
        assert_eq!(run.locks_after, BOTH_FREE);

        // The refusal leads; a failed removal or restart is not lost.
        let run = upgrade_installed_tree(UpgradeCase {
            widen_top_level: true,
            retire_fails: Some("cannot remove x"),
            systemctl_fails: Some("restart timed out"),
            ..Default::default()
        });
        let why = run.outcome.as_ref().unwrap_err();
        assert!(
            why.contains("'rec'")
                && why.contains("removing the old units failed: cannot remove x")
                && why.contains("the helper restart failed"),
            "{why}"
        );
    }

    #[test]
    fn the_host_upgrade_looks_for_the_retired_units_below_the_hosts_own_root() {
        // `upgrade` binds the cleanup to the host and cannot run in a test, and
        // every other test hands the cleanup a scratch root. A production root
        // that named no real directory would pass them all and remove nothing,
        // without a word (bd DAS-Backup-Manager-7rf, the review's N-2).
        assert_eq!(RETIRE_ROOT, "/");
    }

    #[test]
    fn without_systemd_the_files_are_upgraded_under_both_locks_and_the_restart_is_left_to_the_operator()
     {
        for init in [InitSystem::Sysvinit, InitSystem::Openrc] {
            let run = upgrade_installed_tree(UpgradeCase {
                init: Some(init.clone()),
                ..Default::default()
            });

            assert_eq!(run.outcome, Ok(SetupOutcome::RestartDeferred), "{init:?}");
            assert_eq!(exit_status(SetupOutcome::RestartDeferred), 3);
            assert_eq!(run.steps, steps_under_both_locks(false), "{init:?}");
            assert_eq!(run.locks_after, BOTH_FREE, "{init:?}");
            assert_eq!(run.config.general.version, buttered_dasd::VERSION);
            assert_eq!(
                run.lines[run.lines.len() - 2..],
                [
                    format!(
                        "The D-Bus helper is not a systemd unit on this init system: if \
                         btrdasd-helper is running, restart it — it keeps running the binary it \
                         started with, and one older than {} cannot read a run whose snapshot \
                         counts are unknown.",
                        buttered_dasd::VERSION
                    ),
                    "Files upgraded; the btrdasd-helper.service restart is deferred (exit 3)."
                        .to_string(),
                ],
                "{init:?}"
            );
        }
    }

    #[test]
    fn an_upgrade_whose_locks_cannot_be_opened_writes_nothing() {
        let unopenable = || Path::new("/dev/null/das.lock").to_path_buf();
        let scratch = tempfile::tempdir().unwrap();
        for site in [
            SetupLockSite {
                backup: unopenable(),
                scrub: scratch.path().join("das-scrub.lock"),
                maintenance: scratch.path().join("das-maintenance.lock"),
            },
            SetupLockSite {
                backup: scratch.path().join("das-backup.lock"),
                scrub: scratch.path().join("das-scrub.lock"),
                maintenance: unopenable(),
            },
        ] {
            let backup = site.backup.clone();
            let run = upgrade_installed_tree(UpgradeCase {
                site: Some(site),
                ..Default::default()
            });

            let error = run.outcome.expect_err("an unopenable lock is never free");
            assert!(error.contains("/dev/null/das.lock"), "{error}");
            assert_eq!(run.changed, Vec::<PathBuf>::new(), "{error}");
            assert_eq!(run.steps, Vec::<String>::new(), "{error}");
            if backup != unopenable() {
                assert!(
                    FileLock::try_acquire(&backup).unwrap().is_some(),
                    "the singleton taken before the failure is let go"
                );
            }
        }
    }

    #[test]
    fn an_upgrade_that_cannot_read_its_config_writes_nothing_and_lets_both_locks_go() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        std::fs::write(&config_path, "this is not = = valid toml [[[\n").unwrap();
        date_back(dir.path());
        let before = tree(dir.path());
        let locks = ScratchLocks::new();
        let reached = std::cell::Cell::new(false);
        let install = |_: &Config, _: &SetupLocks| -> Result<(), Box<dyn std::error::Error>> {
            reached.set(true);
            Ok(())
        };
        let active_state = || Ok("active".to_string());
        let systemctl = |_: &[&str]| -> Result<(), String> {
            reached.set(true);
            Ok(())
        };

        let retire = |_: &mut dyn FnMut(String)| -> Result<(), String> {
            reached.set(true);
            Ok(())
        };

        let outcome = upgrade_with(
            &locks.site,
            &config_path,
            &UpgradeHost {
                relay_up: &|_| true,
                retire: &retire,
                install: &install,
                helper: HelperHost {
                    active_state: &active_state,
                    refuses_manual_stop: &|| Ok("no".to_string()),
                    systemctl: &systemctl,
                },
            },
            &mut |_| {},
            &mut |_| {},
        );

        assert!(outcome.is_err());
        assert!(!reached.get(), "nothing removed, regenerated or restarted");
        assert_eq!(changed(&before, &tree(dir.path())), Vec::<PathBuf>::new());
        assert_eq!(locks.state(), BOTH_FREE);
        assert_eq!(locks.record(), "");
    }

    // The two locks themselves.

    #[test]
    fn setup_takes_the_singleton_then_the_maintenance_lock_and_holds_both_until_dropped() {
        let locks = ScratchLocks::new();

        let taken = match take_setup_locks(&locks.site, "btrdasd setup --upgrade").unwrap() {
            SetupLockAttempt::Taken(taken) => taken,
            SetupLockAttempt::Busy(why) => panic!("both scratch locks are free: {why}"),
        };
        assert_eq!(locks.state(), BOTH_HELD);
        assert_eq!(
            locks.record(),
            format!("btrdasd setup --upgrade pid {}\n", std::process::id()),
            "a job that finds the maintenance lock held can say it is setup"
        );

        // And the singleton names setup, so a backup that finds it held waits
        // for setup instead of skipping its day (bd DAS-Backup-Manager-al9).
        assert_eq!(
            std::fs::read_to_string(&locks.site.backup).unwrap(),
            format!("btrdasd setup --upgrade pid {}\n", std::process::id()),
        );

        drop(taken);
        assert_eq!(locks.state(), BOTH_FREE);
        assert_eq!(locks.record(), "");
        assert_eq!(
            std::fs::read_to_string(&locks.site.backup).unwrap(),
            "",
            "the singleton's record is emptied, never left naming a finished setup"
        );
    }

    #[test]
    fn setup_refused_by_the_singleton_names_its_holder_and_leaves_its_record() {
        let locks = ScratchLocks::new();
        let backup = buttered_dasd::backup::SingletonHeld::try_acquire_at(
            &locks.site.backup,
            "btrdasd backup run",
        )
        .unwrap()
        .unwrap();
        let record = format!("btrdasd backup run pid {}\n", std::process::id());

        match take_setup_locks(&locks.site, "btrdasd setup").unwrap() {
            SetupLockAttempt::Busy(why) => assert!(
                why.contains("is held by btrdasd backup run pid"),
                "names the holder: {why}"
            ),
            SetupLockAttempt::Taken(_) => panic!("the singleton is held"),
        }
        assert_eq!(
            std::fs::read_to_string(&locks.site.backup).unwrap(),
            record,
            "a refused setup must not empty the holder's record"
        );
        drop(backup);
    }

    #[test]
    fn setup_takes_neither_lock_while_a_backup_holds_the_singleton() {
        let locks = ScratchLocks::new();
        let backup = locks.hold_backup();

        match take_setup_locks(&locks.site, "btrdasd setup").unwrap() {
            SetupLockAttempt::Busy(why) => assert_eq!(why, backup_held_line(&locks.site.backup)),
            SetupLockAttempt::Taken(_) => panic!("the singleton is held"),
        }
        assert!(
            !locks.site.maintenance.exists(),
            "the maintenance lock must not be opened once the singleton is held"
        );
        assert_eq!(locks.state(), "backup held, maintenance free");
        drop(backup);
        assert_eq!(locks.state(), BOTH_FREE);
    }

    #[test]
    fn setup_lets_the_singleton_go_while_a_job_holds_the_maintenance_lock() {
        let locks = ScratchLocks::new();
        let scrub = locks.hold_maintenance();

        match take_setup_locks(&locks.site, "btrdasd setup").unwrap() {
            SetupLockAttempt::Busy(why) => assert_eq!(
                why,
                maintenance_held_line(
                    &locks.site.maintenance,
                    &format!("btrdasd scrub run pid {}", std::process::id())
                )
            ),
            SetupLockAttempt::Taken(_) => panic!("the maintenance lock is held"),
        }
        assert_eq!(locks.state(), "backup free, maintenance held");
        drop(scrub);
    }

    #[test]
    fn setup_refuses_while_a_scrub_pass_holds_only_its_singleton() {
        let locks = ScratchLocks::new();
        let pass = locks.hold_scrub_pass();

        match take_setup_locks(&locks.site, "btrdasd setup").unwrap() {
            SetupLockAttempt::Busy(why) => {
                assert_eq!(
                    why,
                    scrub_pass_held_line(
                        &locks.site.scrub,
                        buttered_dasd::maintenance::UNKNOWN_HOLDER
                    )
                );
            }
            SetupLockAttempt::Taken(_) => panic!("a scrub pass is alive"),
        }
        assert!(
            !locks.site.maintenance.exists(),
            "the maintenance lock must not be opened while the pass is alive"
        );
        assert_eq!(locks.state(), BOTH_FREE, "the backup singleton is let go");
        assert_eq!(
            std::fs::read_to_string(&locks.site.backup).unwrap(),
            "",
            "its record emptied, or backup-run.sh would wait for a setup that left"
        );
        assert_eq!(locks.scrub_state(), "held");
        drop(pass);
        assert_eq!(locks.scrub_state(), "free");
    }

    #[test]
    fn setup_holds_the_scrub_singleton_through_its_change_and_lets_it_go() {
        let locks = ScratchLocks::new();
        let mut during = None;
        let mut record = None;
        let ran = under_setup_locks(&locks.site, "btrdasd setup --upgrade", |_| {
            during = Some((locks.scrub_state(), locks.state()));
            record = std::fs::read_to_string(&locks.site.scrub).ok();
            Ok(())
        })
        .unwrap();

        assert_eq!(ran, Locked::Ran(()));
        assert_eq!(
            during,
            Some(("held", BOTH_HELD.to_string())),
            "a scrub pass that fires mid-change must not start"
        );
        // Recorded, so a pass that finds it held waits for setup instead of
        // skipping its month (su1b.2 A4 fix round), and emptied before setup
        // lets go.
        assert_eq!(
            record,
            Some(format!(
                "btrdasd setup --upgrade pid {}\n",
                std::process::id()
            ))
        );
        assert_eq!(
            std::fs::read_to_string(&locks.site.scrub).unwrap(),
            "",
            "the record is emptied before setup lets go"
        );
        assert_eq!(
            locks.scrub_state(),
            "free",
            "let go when the change returns"
        );
        assert_eq!(locks.state(), BOTH_FREE);
    }

    /// A scrub pass that died (SIGKILL: no unwinding, no unlock) leaves its
    /// singleton free with the process, so it does not block setup.
    #[test]
    fn a_scrub_pass_killed_by_sigkill_no_longer_blocks_setup() {
        let locks = ScratchLocks::new();
        // A pass stand-in: one process holding the singleton by flock(2), as
        // `btrdasd scrub run` does. The shell locks its own descriptor, then
        // becomes `sleep` (exec, no fork), so it is the only holder.
        let pass = std::process::Command::new("sh")
            .arg("-c")
            .arg(r#"exec 9<>"$1" && flock -x 9 && exec sleep 600"#)
            .arg("sh")
            .arg(&locks.site.scrub)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("the stand-in runs");
        // SIGKILLed and reaped however the test ends, so no `sleep` outlives it.
        struct Reaped(std::process::Child);
        impl Drop for Reaped {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let mut pass = Reaped(pass);
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !(locks.site.scrub.exists() && locks.scrub_state() == "held") {
            assert!(
                std::time::Instant::now() < deadline,
                "the stand-in never held"
            );
            std::thread::sleep(Duration::from_millis(20));
        }

        let alive = under_setup_locks(&locks.site, "btrdasd setup", |_| Ok(()));
        // SIGKILL, then reap: the pass is dead.
        let _ = pass.0.kill();
        let _ = pass.0.wait();
        let dead = under_setup_locks(&locks.site, "btrdasd setup", |_| Ok(()));

        assert!(
            matches!(alive, Ok(Locked::Refused(_))),
            "refused while the pass lived: {alive:?}"
        );
        assert_eq!(dead.unwrap(), Locked::Ran(()), "ran once it was dead");
    }

    #[test]
    fn a_lock_setup_cannot_open_is_an_error_never_free() {
        let scratch = tempfile::tempdir().unwrap();
        let free_backup = scratch.path().join("das-backup.lock");
        for (site, named) in [
            (
                SetupLockSite {
                    backup: PathBuf::from("/dev/null/das-backup.lock"),
                    scrub: scratch.path().join("das-scrub.lock"),
                    maintenance: scratch.path().join("das-maintenance.lock"),
                },
                "/dev/null/das-backup.lock",
            ),
            (
                SetupLockSite {
                    backup: free_backup.clone(),
                    scrub: scratch.path().join("das-scrub.lock"),
                    maintenance: PathBuf::from("/dev/null/das-maintenance.lock"),
                },
                "/dev/null/das-maintenance.lock",
            ),
            (
                SetupLockSite {
                    backup: free_backup.clone(),
                    scrub: PathBuf::from("/dev/null/das-scrub.lock"),
                    maintenance: scratch.path().join("das-maintenance.lock"),
                },
                "/dev/null/das-scrub.lock",
            ),
        ] {
            match take_setup_locks(&site, "btrdasd setup") {
                Err(e) => assert!(e.contains(named), "{e}"),
                Ok(_) => panic!("{named} cannot be opened, so it is neither taken nor busy"),
            }
        }
        assert!(
            FileLock::try_acquire(&free_backup).unwrap().is_some(),
            "the singleton taken before the failure is let go"
        );
    }

    #[test]
    fn setup_takes_the_very_lock_files_a_backup_takes() {
        let site = SetupLockSite::production();
        assert_eq!(site.backup, Path::new("/run/das-backup.lock"));
        assert_eq!(site.scrub, Path::new("/run/das-scrub.lock"));
        assert_eq!(site.maintenance, Path::new("/run/das-maintenance.lock"));
        // backup-run.sh, as this binary installs it.
        let script = include_str!("../../../scripts/backup-run.sh");
        assert!(script.contains("\nLOCKFILE=\"/run/das-backup.lock\"\n"));
        assert!(script.contains("\nMAINTENANCE_LOCKFILE=\"/run/das-maintenance.lock\"\n"));
    }

    // Every other mode that writes or removes installed files — the wizard,
    // `--modify` and `--force` install; `--uninstall`; `--uninstall-all` —
    // runs its core under the same three locks.

    #[derive(Clone, Copy, Debug)]
    enum Mode {
        Install,
        Uninstall,
        UninstallAll,
    }

    /// `mode`'s core on the tree under `base`, as its root-only binding runs
    /// it on `/`; `--uninstall` and `--uninstall-all` asked to remove the
    /// database too.
    fn run_mode(
        mode: Mode,
        base: &Path,
        config: &Config,
        systemctl: &FakeSystemctl,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (config_path, manifest_path) = installed_paths(base);
        let systemctl = |args: &[&str]| systemctl.run(args);
        match mode {
            Mode::Install => install_to_prefix(config, base, &config_path, &manifest_path),
            Mode::Uninstall => uninstall_with(
                &config_path,
                &manifest_path,
                true,
                &units_dir(base),
                &systemctl,
            ),
            Mode::UninstallAll => {
                uninstall_all_with(base, &config_path, &manifest_path, true, &systemctl)
            }
        }
    }

    /// An installed tree under `base`, with a database, every file dated
    /// [`long_ago`].
    fn installed_tree(base: &Path) -> Config {
        let config = valid_config(base);
        install_config_into(&config, base);
        std::fs::write(&config.general.db_path, "index").unwrap();
        date_back(base);
        config
    }

    #[test]
    fn every_setup_mode_changes_nothing_while_either_lock_is_held() {
        for holding in [Holding::Backup, Holding::Maintenance] {
            for mode in [Mode::Install, Mode::Uninstall, Mode::UninstallAll] {
                let dir = tempfile::tempdir().unwrap();
                let config = installed_tree(dir.path());
                let before = tree(dir.path());
                let locks = ScratchLocks::new();
                let _backup = (holding == Holding::Backup).then(|| locks.hold_backup());
                let _scrub = (holding == Holding::Maintenance).then(|| locks.hold_maintenance());
                let systemctl = FakeSystemctl::new(&[]);

                let ran = under_setup_locks(&locks.site, "btrdasd setup", |_| {
                    run_mode(mode, dir.path(), &config, &systemctl)
                })
                .unwrap();

                let case = format!("{holding:?} {mode:?}");
                let Locked::Refused(why) = ran else {
                    panic!("{case}: ran while a lock was held");
                };
                assert!(
                    why.starts_with("Refused, nothing written or removed: "),
                    "{case}: {why}"
                );
                assert_eq!(
                    changed(&before, &tree(dir.path())),
                    Vec::<PathBuf>::new(),
                    "{case}"
                );
                assert_eq!(systemctl.calls(), Vec::<String>::new(), "{case}");
            }
        }
    }

    #[test]
    fn every_setup_mode_runs_under_both_locks_and_lets_them_go() {
        for mode in [Mode::Install, Mode::Uninstall, Mode::UninstallAll] {
            let dir = tempfile::tempdir().unwrap();
            let config = installed_tree(dir.path());
            let before = tree(dir.path());
            let locks = ScratchLocks::new();
            let systemctl = FakeSystemctl::new(&[]);
            let during = std::cell::RefCell::new(String::new());

            let ran = under_setup_locks(&locks.site, "btrdasd setup --uninstall", |_| {
                *during.borrow_mut() = locks.state();
                run_mode(mode, dir.path(), &config, &systemctl)
            })
            .unwrap();

            assert_eq!(ran, Locked::Ran(()), "{mode:?}");
            assert_eq!(during.into_inner(), BOTH_HELD, "{mode:?}");
            assert!(
                !changed(&before, &tree(dir.path())).is_empty(),
                "{mode:?} changed nothing"
            );
            assert_eq!(locks.state(), BOTH_FREE, "{mode:?}");
            assert_eq!(locks.record(), "", "{mode:?}");
        }
    }

    #[test]
    fn a_setup_change_that_fails_still_lets_both_locks_go() {
        let locks = ScratchLocks::new();
        let ran: Result<Locked<()>, _> = under_setup_locks(&locks.site, "btrdasd setup", |_| {
            Err("1 systemd unit operation(s) failed".into())
        });
        assert_eq!(
            ran.unwrap_err().to_string(),
            "1 systemd unit operation(s) failed"
        );
        assert_eq!(locks.state(), BOTH_FREE);
        assert_eq!(locks.record(), "");
    }

    /// Run `check_with` with fixed answers from the host, returning the report.
    fn run_check(
        config_path: &Path,
        manifest_path: &Path,
        relay_up: bool,
        export_db: Result<String, String>,
    ) -> Vec<String> {
        run_check_scrub(
            config_path,
            manifest_path,
            relay_up,
            export_db,
            Ok(HEALTHY_SCRUB_SHOW.to_string()),
        )
    }

    /// What systemd prints for a `das-scrub.service` carrying the generated unit.
    const HEALTHY_SCRUB_SHOW: &str =
        "LoadState=loaded\nNice=-20\nIOSchedulingClass=2\nIOSchedulingPriority=0\n";

    /// [`run_check`] with the scrub unit's `systemctl show` answer chosen.
    fn run_check_scrub(
        config_path: &Path,
        manifest_path: &Path,
        relay_up: bool,
        export_db: Result<String, String>,
        scrub_unit: Result<String, String>,
    ) -> Vec<String> {
        let dep =
            |name: &str, required: bool, path: Option<&str>| crate::setup::detect::DepStatus {
                name: name.to_string(),
                required,
                path: path.map(str::to_string),
            };
        let probes = CheckProbes {
            relay_up: &|_| relay_up,
            export_db: &|| export_db.clone(),
            // The rule as installed under the test's root, beside the config.
            io_rule: &|| {
                read_installed_io_rule(
                    &config_path
                        .parent()
                        .and_then(Path::parent)
                        .unwrap()
                        .join("udev/rules.d/99-das-backup-io-scheduler.rules"),
                )
            },
            active_scheduler: &|_| Err("not read in this test".to_string()),
            scrub_unit: &|| scrub_unit.clone(),
            // `mailx` stands for "asked for only when email is enabled".
            dependencies: &|email_enabled| {
                let mut deps = vec![
                    dep("btrbk", true, Some("/usr/bin/btrbk")),
                    dep("smartctl", true, None),
                    dep("mbuffer", false, None),
                ];
                if email_enabled {
                    deps.push(dep("mailx", true, Some("/usr/bin/mailx")));
                }
                deps
            },
        };
        // The report's own lines, in order: what each test below asserts on.
        // How they are laid out is `render_check`'s, tested on its own.
        check_sections(config_path, manifest_path, &probes)
            .unwrap()
            .into_iter()
            .flat_map(|sec| sec.lines)
            .map(|l| l.text)
            .collect()
    }

    /// A host that never ran `setup --upgrade` after the priority change, or a
    /// drop-in that lowers it, shows in `setup --check`; the generated values
    /// and a name-spelled class pass (bd DAS-Backup-Manager-su1b.1).
    #[test]
    fn check_reads_the_scrub_units_effective_priority_back() {
        let dir = tempfile::tempdir().unwrap();
        let config = valid_config(dir.path());
        let (config_path, manifest_path) = install_config_into(&config, dir.path());
        let check = |shown: Result<String, String>| {
            run_check_scrub(&config_path, &manifest_path, true, Ok(String::new()), shown)
                .into_iter()
                .filter(|l| l.contains("das-scrub.service"))
                .collect::<Vec<_>>()
        };
        let ok = "das-scrub.service runs at nice -20, best-effort I/O level 0";

        assert_eq!(check(Ok(HEALTHY_SCRUB_SHOW.to_string())), vec![ok]);
        assert_eq!(
            check(Ok(
                "LoadState=loaded\nNice=-20\nIOSchedulingClass=best-effort\nIOSchedulingPriority=0\n".into()
            )),
            vec![ok]
        );
        // The unit as it was before the change: nice 19, idle class (3) level 7.
        let stale = check(Ok(
            "LoadState=loaded\nNice=19\nIOSchedulingClass=3\nIOSchedulingPriority=7\n".into(),
        ));
        assert!(stale[0].contains("DIFFERS"), "{stale:?}");
        assert!(
            stale[0].contains("Nice=19 IOSchedulingClass=3"),
            "{stale:?}"
        );
        assert!(stale[1].contains("setup --upgrade"), "{stale:?}");
        // One property off is enough, each of the three on its own.
        let nice = check(Ok(
            "LoadState=loaded\nNice=0\nIOSchedulingClass=2\nIOSchedulingPriority=0\n".into(),
        ));
        assert!(nice[0].contains("DIFFERS"), "{nice:?}");
        let class = check(Ok(
            "LoadState=loaded\nNice=-20\nIOSchedulingClass=3\nIOSchedulingPriority=0\n".into(),
        ));
        assert!(class[0].contains("DIFFERS"), "{class:?}");
        let level = check(Ok(
            "LoadState=loaded\nNice=-20\nIOSchedulingClass=2\nIOSchedulingPriority=4\n".into(),
        ));
        assert!(level[0].contains("DIFFERS"), "{level:?}");
        // systemd answers `show` for a unit with no file, defaults and exit 0:
        // that is "not loaded", never a comparison against its defaults.
        let missing = check(Ok(
            "LoadState=not-found\nNice=0\nIOSchedulingClass=2\nIOSchedulingPriority=4\n".into(),
        ));
        assert_eq!(
            missing,
            vec![
                "das-scrub.service is not loaded (LoadState=not-found)".to_string(),
                "  Install das-scrub.service: sudo btrdasd setup --upgrade (between runs)"
                    .to_string(),
            ]
        );
        // A masked unit is a deliberate stop: unmask, never reinstall.
        let masked = check(Ok(
            "LoadState=masked\nNice=-20\nIOSchedulingClass=2\nIOSchedulingPriority=0\n".into(),
        ));
        assert!(masked[0].contains("LoadState=masked"), "{masked:?}");
        assert!(masked[1].contains("systemctl unmask"), "{masked:?}");
        assert!(!masked[1].contains("setup --upgrade"), "{masked:?}");
        // The generated values in a unit systemd has not loaded are not "fine".
        let unloaded = check(Ok(
            "LoadState=not-found\nNice=-20\nIOSchedulingClass=2\nIOSchedulingPriority=0\n".into(),
        ));
        assert!(unloaded[0].contains("not loaded"), "{unloaded:?}");
        // A probe that failed, or printed none of the properties, is not "fine".
        let failed = check(Err("systemctl could not be run: x".into()));
        assert!(failed[0].contains("could not be read back"), "{failed:?}");
        let empty = check(Ok(String::new()));
        assert!(empty[0].contains("(not reported)"), "{empty:?}");
    }

    /// Only systemd has the scrub unit: on another init system `check` asks
    /// systemd nothing about it. The probe's answer here would print a line if
    /// it were asked, so a missing line means it was not.
    #[test]
    fn check_asks_no_scrub_unit_priority_on_another_init_system() {
        for system in [InitSystem::Openrc, InitSystem::Sysvinit] {
            let dir = tempfile::tempdir().unwrap();
            let mut config = valid_config(dir.path());
            config.init.system = system.clone();
            let (config_path, manifest_path) = install_config_into(&config, dir.path());

            let lines = run_check_scrub(
                &config_path,
                &manifest_path,
                true,
                Ok(String::new()),
                Err("systemctl must not be asked".into()),
            );

            assert!(
                !lines.iter().any(|l| l.contains("das-scrub.service")),
                "{system:?}: {lines:?}"
            );
        }
    }

    #[test]
    fn check_points_at_setup_when_there_is_no_config() {
        let dir = tempfile::tempdir().unwrap();
        let (config_path, manifest_path) = installed_paths(dir.path());

        let lines = run_check(&config_path, &manifest_path, true, Ok(String::new()));

        assert_eq!(
            lines,
            vec![
                format!("Config not found at {}", config_path.display()),
                "  Run: sudo btrdasd setup".to_string(),
            ]
        );
    }

    #[test]
    fn check_reports_a_healthy_install_line_by_line() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = valid_config(dir.path());
        config.email.enabled = true;
        assert_eq!(config.validate(), Vec::<String>::new());
        let (config_path, manifest_path) = install_config_into(&config, dir.path());
        let total = manifest_lines(&manifest_path).len();

        let lines = run_check(&config_path, &manifest_path, true, Ok(String::new()));

        assert_eq!(
            lines,
            vec![
                format!("Config found: {}", config_path.display()),
                "Config is valid".to_string(),
                "Mail relay reachable at 127.0.0.1:25".to_string(),
                format!("All {total} generated files present"),
                "das-scrub.service runs at nice -20, best-effort I/O level 0".to_string(),
                "Target tgt has no mount_uuid — found by drive serial only, and verified only \
                 as a mount point, not as its filesystem"
                    .to_string(),
                "  Its drive is not attached (or holds no BTRFS filesystem) — attach it and run \
                 setup --check again to read its UUID"
                    .to_string(),
                "I/O scheduler rule current (mq-deadline pinned on the target drives at every \
                 add/change)"
                    .to_string(),
                "No target drive attached — their I/O scheduler could not be checked".to_string(),
                "Target tgt not attached — udisks visibility could not be checked".to_string(),
                "btrbk (/usr/bin/btrbk)".to_string(),
                "smartctl (required, not found)".to_string(),
                "mbuffer (optional, not found)".to_string(),
                "mailx (/usr/bin/mailx)".to_string(),
            ]
        );
    }

    /// A key a known table does not have is a warning naming it and the
    /// nearest key; a clean config has none (bd DAS-Backup-Manager-28il).
    #[test]
    fn check_warns_about_an_unknown_key_with_a_hint() {
        let dir = tempfile::tempdir().unwrap();
        let config = valid_config(dir.path());
        let (config_path, manifest_path) = install_config_into(&config, dir.path());
        let warned = |lines: &[String]| {
            lines
                .iter()
                .filter(|l| l.starts_with("Config warning"))
                .cloned()
                .collect::<Vec<_>>()
        };
        let lines = run_check(&config_path, &manifest_path, true, Ok(String::new()));
        assert_eq!(warned(&lines), Vec::<String>::new(), "{lines:?}");
        let typo = std::fs::read_to_string(&config_path).unwrap().replacen(
            "[schedule]\n",
            "[schedule]\nincrementl = \"03:00\"\n",
            1,
        );
        std::fs::write(&config_path, typo).unwrap();
        let lines = run_check(&config_path, &manifest_path, true, Ok(String::new()));
        assert_eq!(
            warned(&lines),
            [
                "Config warning: schedule.incrementl is not a key this version reads \
              (did you mean incremental?)"
            ],
            "{lines:?}"
        );
        assert!(lines.contains(&"Config is valid".to_string()), "{lines:?}");
    }

    #[test]
    fn check_reports_config_errors_a_missing_manifest_and_an_unread_udev_database() {
        let dir = tempfile::tempdir().unwrap();
        let (config_path, manifest_path) = installed_paths(dir.path());
        let mut config = Config::default();
        config.email.enabled = false;
        config.save(&config_path).unwrap();
        let errors = config.validate();
        assert!(!errors.is_empty(), "a config with no source or target");

        let lines = run_check(
            &config_path,
            &manifest_path,
            false,
            Err("udevadm info --export-db exited with 1".to_string()),
        );

        let mut expected = vec![format!("Config found: {}", config_path.display())];
        expected.extend(errors.iter().map(|e| format!("Config error: {e}")));
        // Email is off: the relay is not reported on at all, and the
        // email-only dependency is not asked for.
        expected.extend([
            "No manifest found. Files may be from a manual install.".to_string(),
            "das-scrub.service runs at nice -20, best-effort I/O level 0".to_string(),
            "I/O scheduler rule /etc/udev/rules.d/99-das-backup-io-scheduler.rules MISSING"
                .to_string(),
            "  Fix with: sudo btrdasd setup --upgrade".to_string(),
            "I/O scheduler of the drives NOT checked: udevadm info --export-db exited with 1"
                .to_string(),
            "udisks visibility NOT checked: udevadm info --export-db exited with 1".to_string(),
            "btrbk (/usr/bin/btrbk)".to_string(),
            "smartctl (required, not found)".to_string(),
            "mbuffer (optional, not found)".to_string(),
        ]);
        assert_eq!(lines, expected);
    }

    #[test]
    fn check_explains_an_unreachable_relay_and_singles_out_the_bridge_port() {
        let dir = tempfile::tempdir().unwrap();
        let (config_path, manifest_path) = installed_paths(dir.path());
        let relay_lines = |port: u16| -> Vec<String> {
            relay_config(port).save(&config_path).unwrap();
            run_check(&config_path, &manifest_path, false, Ok(String::new()))
                .into_iter()
                .skip_while(|l| !l.starts_with("Mail relay"))
                .take_while(|l| !l.starts_with("No manifest"))
                .collect()
        };

        // 1025 is Protonmail Bridge: the config predates the relay, and
        // `--upgrade` migrates it.
        assert_eq!(
            relay_lines(1025),
            vec![
                "Mail relay UNREACHABLE at 127.0.0.1:1025",
                "  Port 1025 is Protonmail Bridge, which this version no longer uses.",
                "  Fix with: sudo btrdasd setup --upgrade",
            ]
        );
        // Any other port: an upgrade would change nothing, so do not offer it.
        assert_eq!(
            relay_lines(25),
            vec![
                "Mail relay UNREACHABLE at 127.0.0.1:25",
                "  Reports will be saved to disk but not delivered.",
            ]
        );
    }

    /// What the operator reads: the lines that need a reader come first,
    /// status word first, with the lines that belong to them; routine lines
    /// follow by topic; a RESULT row per topic closes it. Every report line
    /// is on the page exactly once (bd DAS-Backup-Manager-3gzs.12).
    #[test]
    fn check_puts_what_needs_a_reader_first_and_closes_with_a_result() {
        let dir = tempfile::tempdir().unwrap();
        let (config_path, manifest_path) = installed_paths(dir.path());
        relay_config(1025).save(&config_path).unwrap();
        let sections = |relay_up| {
            let dep = |name: &str, required: bool| crate::setup::detect::DepStatus {
                name: name.to_string(),
                required,
                path: None,
            };
            let probes = CheckProbes {
                relay_up: &move |_| relay_up,
                export_db: &|| Ok(String::new()),
                io_rule: &|| Ok(None),
                active_scheduler: &|_| Err("no".to_string()),
                scrub_unit: &|| Ok(HEALTHY_SCRUB_SHOW.to_string()),
                dependencies: &|_| vec![dep("smartctl", true)],
            };
            check_sections(&config_path, &manifest_path, &probes).unwrap()
        };
        let all = sections(false);
        let flat: Vec<String> = all
            .iter()
            .flat_map(|s| s.lines.iter().map(|l| l.text.clone()))
            .collect();
        let text = render_check(&all);
        assert_eq!(text[0], "━━ btrdasd setup --check ━━", "{text:#?}");
        // The deciding block, before any routine topic.
        let attention = text
            .iter()
            .position(|l| l == "── NEEDS ATTENTION ──")
            .unwrap();
        let first_topic = text
            .iter()
            .position(|l| l.starts_with("── ") && !l.contains("ATTENTION"))
            .unwrap();
        assert!(attention < first_topic, "{text:#?}");
        assert_eq!(
            text[attention + 1..attention + 4],
            [
                "  FAIL  Mail relay UNREACHABLE at 127.0.0.1:1025",
                "        Port 1025 is Protonmail Bridge, which this version no longer uses.",
                "        Fix with: sudo btrdasd setup --upgrade",
            ],
            "{text:#?}"
        );
        // Nothing added, nothing lost: every report line shows once, in the
        // text or its continuation.
        let strip = |l: &str| {
            let t = l.trim();
            for w in ["FAIL ", "WARN "] {
                if let Some(rest) = t.strip_prefix(w) {
                    return rest.trim().to_string();
                }
            }
            t.to_string()
        };
        for line in &flat {
            let want = flat.iter().filter(|l| l.trim() == line.trim()).count();
            let got = text.iter().filter(|t| strip(t) == line.trim()).count();
            assert_eq!(got, want, "{line:?} in {text:#?}");
        }
        // The RESULT closes the page, one row per topic, status in a column.
        let result = text.iter().position(|l| l == "RESULT").unwrap();
        assert!(result > first_topic);
        assert!(
            text[result + 1..].contains(
                &"  Mail relay              FAIL  1 line to read, listed above".to_string()
            ),
            "{text:#?}"
        );
        assert!(
            text[result + 1..].contains(
                &"  Dependencies            FAIL  1 line to read, listed above".to_string()
            ),
            "{text:#?}"
        );
        // A healthy relay: no relay line in the block, the row is OK.
        let healthy = render_check(&sections(true));
        assert!(
            healthy.contains(&"  Mail relay              OK".to_string()),
            "{healthy:#?}"
        );
        assert!(
            !healthy.iter().any(|l| l.contains("UNREACHABLE")),
            "{healthy:#?}"
        );
    }

    /// The status each report function gives its lines is its own decision,
    /// with a continuation line carrying none.
    #[test]
    fn check_lines_carry_the_status_their_check_decided() {
        use LineStatus::{Fail, Ok as Good, Warn};
        let st = |l: &[CheckLine]| l.iter().map(|c| c.status).collect::<Vec<_>>();
        assert_eq!(
            st(&scrub_priority_report(Ok("LoadState=not-found\n".into()))),
            [Some(Fail), None]
        );
        assert_eq!(st(&scrub_priority_report(Err("x".into()))), [Some(Warn)]);
        assert_eq!(
            st(&scrub_priority_report(Ok(HEALTHY_SCRUB_SHOW.into()))),
            [Some(Good)]
        );
        assert_eq!(
            st(&udisks_report(
                Ok(export_db(false, true)),
                &exposure_config()
            )),
            [Some(Fail), None, Some(Good), Some(Warn)]
        );
        let mut c = Config::default();
        c.das.io_scheduler = "mq-deadline".into();
        assert_eq!(
            st(&io_scheduler_rule_report(Ok(None), &c)),
            [Some(Fail), None]
        );
        assert_eq!(
            st(&io_scheduler_rule_report(Err("e".into()), &c)),
            [Some(Warn)]
        );
    }

    /// The RESULT status comes from the check that made the line, not from
    /// words in it: a failing line worded with none of today's words still
    /// reads FAIL (bd DAS-Backup-Manager-3gzs.13).
    #[test]
    fn check_result_status_is_not_inferred_from_words() {
        let sec = CheckSection {
            name: "Disks",
            lines: vec![CheckLine::fail("Disk sda is gone")],
        };
        let text = render_check(&[sec]);
        assert!(
            text.iter()
                .any(|l| l.starts_with("  Disks") && l.contains("FAIL")),
            "{text:#?}"
        );
    }

    #[test]
    fn check_names_each_generated_file_that_has_gone_missing() {
        let dir = tempfile::tempdir().unwrap();
        let (config_path, manifest_path) =
            install_config_into(&valid_config(dir.path()), dir.path());
        let installed = manifest_lines(&manifest_path);
        let total = installed.len();
        let gone = dir.path().join("etc/btrbk/btrbk.conf");
        assert!(installed.contains(&gone.to_string_lossy().into_owned()));
        std::fs::remove_file(&gone).unwrap();

        let lines = run_check(&config_path, &manifest_path, true, Ok(String::new()));

        let at = lines
            .iter()
            .position(|l| l.contains("generated files"))
            .expect("the manifest is always reported on");
        assert_eq!(
            lines[at..at + 3],
            [
                format!("1 of {total} generated files missing:"),
                format!("    {}", gone.display()),
                "  Fix with: sudo btrdasd setup --upgrade".to_string(),
            ]
        );
    }

    #[test]
    fn cmake_installed_paths_follow_the_install_prefix() {
        let paths = cmake_installed_paths("/opt/das");
        for expected in [
            "/opt/das/bin/btrdasd",
            "/opt/das/bin/btrdasd-gui",
            "/opt/das/libexec/btrdasd-helper",
            "/opt/das/lib/das-backup/backup-run.sh",
            "/opt/das/share/man/man1/btrdasd.1",
            // Legacy FFI artifacts from 0.7.22.1 and earlier: no longer
            // installed, still cleaned up (bd DAS-Backup-Manager-5xo).
            "/opt/das/lib/libbuttered_dasd_ffi.so",
            "/opt/das/include/btrdasd_ffi.h",
        ] {
            assert!(paths.iter().any(|p| p == expected), "missing {expected}");
        }
        // Each entry is handed to remove_file, so each must be a full path.
        for p in &paths {
            assert!(p.starts_with('/') && p.len() > 1, "not absolute: {p:?}");
        }
        assert!(
            cmake_installed_paths("/usr")
                .iter()
                .any(|p| p == "/usr/bin/btrdasd")
        );
    }

    /// The helper's unit is a regular file cmake installed, not a linked
    /// unit, so it keeps `disable --now`.
    const UNINSTALL_ALL_UNIT_CALLS: [&str; 8] = [
        UNINSTALL_UNIT_CALLS[0],
        UNINSTALL_UNIT_CALLS[1],
        UNINSTALL_UNIT_CALLS[2],
        UNINSTALL_UNIT_CALLS[3],
        UNINSTALL_UNIT_CALLS[4],
        UNINSTALL_UNIT_CALLS[5],
        "disable --now btrdasd-helper.service",
        "daemon-reload",
    ];

    /// A fake cmake-installed tree under `root` for `prefix`: the CLI binary
    /// and the script directory with a file the list does not name.
    fn cmake_tree(root: &Path, prefix: &str) -> (PathBuf, PathBuf) {
        let bin = under_root(root, &format!("{prefix}/bin/btrdasd"));
        let libdir = under_root(root, &format!("{prefix}/lib/das-backup"));
        std::fs::create_dir_all(bin.parent().unwrap()).unwrap();
        std::fs::create_dir_all(&libdir).unwrap();
        std::fs::write(&bin, "bin").unwrap();
        std::fs::write(libdir.join("backup-run.sh"), "#!/bin/bash\n").unwrap();
        std::fs::write(libdir.join("left-by-an-older-release.sh"), "#!/bin/bash\n").unwrap();
        (bin, libdir)
    }

    #[test]
    fn under_root_maps_an_absolute_path_into_the_root() {
        assert_eq!(
            under_root(Path::new("/"), "/usr/bin/btrdasd"),
            PathBuf::from("/usr/bin/btrdasd")
        );
        assert_eq!(
            under_root(Path::new("/tmp/pkg"), "/usr/bin/btrdasd"),
            PathBuf::from("/tmp/pkg/usr/bin/btrdasd")
        );
    }

    #[test]
    fn uninstall_all_removes_the_cmake_tree_under_the_configured_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let (config_path, manifest_path) = installed_paths(root);
        let mut config = valid_config(root);
        config.general.install_prefix = "/opt/das".to_string();
        config.save(&config_path).unwrap();
        let generated = root.join("etc/btrbk/btrbk.conf");
        std::fs::create_dir_all(generated.parent().unwrap()).unwrap();
        std::fs::write(&generated, "generated").unwrap();
        std::fs::write(&manifest_path, generated.to_string_lossy().as_bytes()).unwrap();

        let (bin, libdir) = cmake_tree(root, "/opt/das");
        let (other_prefix_bin, _) = cmake_tree(root, "/usr");
        let state_dir = root.join("var/lib/das-backup");
        std::fs::create_dir_all(&state_dir).unwrap();
        let systemctl = FakeSystemctl::new(&[]);

        uninstall_all_with(root, &config_path, &manifest_path, false, &|args| {
            systemctl.run(args)
        })
        .unwrap();

        // The helper service is stopped as well as the timers.
        assert_eq!(systemctl.calls(), UNINSTALL_ALL_UNIT_CALLS);
        assert!(!generated.exists(), "phase 1 removes the manifest's files");
        assert!(!bin.exists());
        assert!(
            !libdir.exists(),
            "the script directory goes with its contents"
        );
        assert!(!state_dir.exists(), "an empty state directory is removed");
        assert!(
            other_prefix_bin.exists(),
            "only the configured prefix is this install's to remove"
        );
    }

    #[test]
    fn uninstall_all_falls_back_to_usr_without_a_config_and_keeps_the_database() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let (config_path, manifest_path) = installed_paths(root);
        std::fs::create_dir_all(manifest_path.parent().unwrap()).unwrap();
        std::fs::write(&manifest_path, "").unwrap();
        let (bin, libdir) = cmake_tree(root, "/usr");
        let db = root.join("var/lib/das-backup/backup-index.db");
        std::fs::create_dir_all(db.parent().unwrap()).unwrap();
        std::fs::write(&db, "index").unwrap();
        // A helper service that will not stop is a warning, not a reason to
        // leave the files installed.
        let systemctl = FakeSystemctl::new(&["btrdasd-helper.service"]);

        uninstall_all_with(root, &config_path, &manifest_path, true, &|args| {
            systemctl.run(args)
        })
        .unwrap();

        assert_eq!(systemctl.calls(), UNINSTALL_ALL_UNIT_CALLS);
        assert!(!bin.exists());
        assert!(!libdir.exists());
        // With no config the database location is unknown, so `--remove-db`
        // removes nothing, and its directory is left because it is not empty.
        assert!(db.exists());
    }

    /// Every file `cmake --install` writes for prefix `/usr`, read off the
    /// `install()` rules in CMakeLists.txt and gui/CMakeLists.txt, plus what
    /// older releases installed and this one does not: the two FFI artifacts
    /// and the four backup units (bd DAS-Backup-Manager-7rf).
    const CMAKE_PATHS_USR: [&str; 28] = [
        "/usr/bin/btrdasd",
        "/usr/bin/btrdasd-gui",
        "/usr/libexec/btrdasd-helper",
        "/usr/lib/libbuttered_dasd_ffi.so",
        "/usr/include/btrdasd_ffi.h",
        "/usr/share/dbus-1/system.d/org.dasbackup.Helper1.conf",
        "/usr/share/dbus-1/system-services/org.dasbackup.Helper1.service",
        "/usr/share/polkit-1/actions/org.dasbackup.policy",
        "/usr/share/man/man1/btrdasd.1",
        "/usr/share/bash-completion/completions/btrdasd",
        "/usr/share/zsh/site-functions/_btrdasd",
        "/usr/share/fish/vendor_completions.d/btrdasd.fish",
        "/usr/share/applications/org.theboscoclub.btrdasd-gui.desktop",
        "/usr/share/icons/hicolor/scalable/apps/btrdasd-gui.svg",
        "/usr/share/kxmlgui5/btrdasd-gui/btrdasd-gui.rc",
        "/usr/lib/das-backup/backup-run.sh",
        "/usr/lib/das-backup/backup-verify.sh",
        "/usr/lib/das-backup/boot-archive-cleanup.sh",
        "/usr/lib/das-backup/das-wipe-all-drives-and-partition-from-scratch.sh",
        "/usr/lib/das-backup/install-backup-timer.sh",
        "/usr/lib/das-backup/recovery-os-vm.sh",
        "/usr/lib/das-backup/config/btrbk.conf",
        "/usr/lib/das-backup/libvirt/recovery-os-updater.xml",
        "/usr/lib/systemd/system/btrdasd-helper.service",
        "/usr/lib/systemd/system/das-backup.service",
        "/usr/lib/systemd/system/das-backup-full.service",
        "/usr/lib/systemd/system/das-backup.timer",
        "/usr/lib/systemd/system/das-backup-full.timer",
    ];

    #[test]
    fn cmake_installed_paths_are_exactly_what_cmake_installs_for_the_prefix() {
        assert_eq!(cmake_installed_paths("/usr"), CMAKE_PATHS_USR);

        // CMakeLists.txt installs the units with a RELATIVE destination,
        // `lib/systemd/system`, so they move with the prefix like everything
        // else. A list that names them at a fixed `/lib/systemd/system` both
        // misses the real files and reaches for ones this install never wrote.
        let local: Vec<String> = CMAKE_PATHS_USR
            .iter()
            .map(|p| p.replacen("/usr/", "/usr/local/", 1))
            .collect();
        assert_eq!(cmake_installed_paths("/usr/local"), local);
        for p in cmake_installed_paths("/usr/local") {
            assert!(p.starts_with("/usr/local/"), "outside the prefix: {p}");
        }
    }

    /// Every file under `dir`, for asserting a tree was left alone.
    fn files_under(dir: &Path) -> Vec<PathBuf> {
        let mut out: Vec<PathBuf> = walkdir::WalkDir::new(dir)
            .into_iter()
            .map(|e| e.unwrap().path().to_path_buf())
            .collect();
        out.sort();
        out
    }

    #[test]
    fn uninstall_all_after_a_normal_install_uses_the_configured_prefix() {
        // The manifest of a normal install lists config.toml, so phase 1
        // deletes it. The prefix has to be read before that: read afterwards,
        // every full uninstall fell back to /usr, left a /usr/local install in
        // place, and removed whatever sat at the same paths under /usr.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let mut config = valid_config(root);
        config.general.install_prefix = "/usr/local".to_string();
        let (config_path, manifest_path) = install_config_into(&config, root);
        assert!(
            manifest_lines(&manifest_path).contains(&config_path.to_string_lossy().into_owned()),
            "fixture: a normal install's manifest lists the config"
        );

        let (bin, libdir) = cmake_tree(root, "/usr/local");
        let unit = root.join("usr/local/lib/systemd/system/das-backup.service");
        std::fs::create_dir_all(unit.parent().unwrap()).unwrap();
        std::fs::write(&unit, "[Unit]\n").unwrap();

        // The same paths under /usr, and the unit at the fixed location the
        // list used to name: none of it is this install's.
        cmake_tree(root, "/usr");
        for decoy in [
            "usr/lib/systemd/system/das-backup.service",
            "lib/systemd/system/das-backup.service",
        ] {
            let decoy = root.join(decoy);
            std::fs::create_dir_all(decoy.parent().unwrap()).unwrap();
            std::fs::write(&decoy, "[Unit]\n").unwrap();
        }
        let outside = |root: &Path| -> Vec<PathBuf> {
            let mut all = files_under(&root.join("lib"));
            all.extend(
                files_under(&root.join("usr"))
                    .into_iter()
                    .filter(|p| !p.starts_with(root.join("usr/local"))),
            );
            all
        };
        let before = outside(root);
        assert!(before.iter().any(|p| p.ends_with("usr/bin/btrdasd")));
        let systemctl = FakeSystemctl::new(&[]);

        uninstall_all_with(root, &config_path, &manifest_path, false, &|args| {
            systemctl.run(args)
        })
        .unwrap();

        assert!(!config_path.exists(), "fixture: phase 1 removed the config");
        assert!(!bin.exists(), "the /usr/local binary was left behind");
        assert!(!libdir.exists(), "the /usr/local script directory was left");
        assert!(!unit.exists(), "the /usr/local unit was left behind");
        assert_eq!(outside(root), before, "files outside the prefix changed");
    }

    // -----------------------------------------------------------------
    // bd DAS-Backup-Manager-6wt fix round 4 — every file setup writes is
    // replaced whole (a new file renamed into place), keeps its mode, and a
    // write that fails names the file and leaves the old one
    // -----------------------------------------------------------------

    fn inode_of(path: &Path) -> u64 {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(path).unwrap().ino()
    }

    fn mode_of(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o7777
    }

    /// Where an install under `base` puts the script `name`: beneath the
    /// configured prefix.
    fn installed_script(base: &Path, config: &Config, name: &str) -> PathBuf {
        under_root(
            base,
            &format!("{}/lib/das-backup/{name}", config.general.install_prefix),
        )
    }

    #[test]
    fn install_replaces_each_file_whole_and_a_reader_of_the_old_one_reads_it_to_the_end() {
        use std::io::Read;
        let dir = tempfile::tempdir().unwrap();
        let config = valid_config(dir.path());
        let (config_path, manifest_path) = install_config_into(&config, dir.path());
        let script = installed_script(dir.path(), &config, "backup-run.sh");
        // An older script — dated long ago, so the 2lj guard lets it go — and
        // larger than any read buffer, so a reader is part-way in, as a
        // running bash is.
        let old: Vec<u8> = (0..20_000u32)
            .flat_map(|i| format!("# old backup-run.sh line {i}\n").into_bytes())
            .collect();
        std::fs::write(&script, &old).unwrap();
        date_back(dir.path());
        let before = inode_of(&script);
        let mut reader = std::fs::File::open(&script).unwrap();
        let mut first = vec![0u8; 4096];
        reader.read_exact(&mut first).unwrap();

        install_to_prefix(&config, dir.path(), &config_path, &manifest_path).unwrap();

        let mut rest = Vec::new();
        reader.read_to_end(&mut rest).unwrap();
        assert!(
            [first, rest].concat() == old,
            "the script a run has open must stay the old one, whole"
        );
        assert_ne!(inode_of(&script), before, "a new file, renamed into place");
        assert!(
            std::fs::read_to_string(&script)
                .unwrap()
                .starts_with("#!/bin/bash"),
            "a new open reads the new script"
        );
    }

    #[test]
    fn install_keeps_each_files_mode_and_makes_the_scripts_executable() {
        let dir = tempfile::tempdir().unwrap();
        let config = valid_config(dir.path());
        let (config_path, manifest_path) = install_config_into(&config, dir.path());
        let btrbk = dir.path().join("etc/btrbk/btrbk.conf");
        let unit = dir.path().join("etc/systemd/system/das-backup.service");
        let script = installed_script(dir.path(), &config, "boot-archive-cleanup.sh");
        // The operator made btrbk.conf private and the unit group-writable; a
        // script lost its execute bits.
        std::fs::set_permissions(&btrbk, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::set_permissions(&unit, std::fs::Permissions::from_mode(0o664)).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o644)).unwrap();
        date_back(dir.path());
        let (b, u) = (inode_of(&btrbk), inode_of(&unit));

        install_to_prefix(&config, dir.path(), &config_path, &manifest_path).unwrap();

        assert!(
            inode_of(&btrbk) != b && inode_of(&unit) != u,
            "both replaced"
        );
        assert_eq!(mode_of(&btrbk), 0o600, "btrbk.conf keeps its mode");
        assert_eq!(mode_of(&unit), 0o664, "the unit keeps its mode");
        assert_eq!(mode_of(&script), 0o755, "a script is always executable");
    }

    #[test]
    fn install_over_private_files_leaves_every_one_private() {
        // The reviewer's probe: config.toml, btrbk.conf and a unit, made
        // 0600, then installed over. The manifest too.
        let dir = tempfile::tempdir().unwrap();
        let config = valid_config(dir.path());
        let (config_path, manifest_path) = install_config_into(&config, dir.path());
        let btrbk = dir.path().join("etc/btrbk/btrbk.conf");
        let unit = dir.path().join("etc/systemd/system/das-backup.service");
        let private = [&config_path, &btrbk, &unit, &manifest_path];
        for path in private {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        date_back(dir.path());
        let before: Vec<u64> = private.iter().map(|p| inode_of(p)).collect();

        install_to_prefix(&config, dir.path(), &config_path, &manifest_path).unwrap();

        for (path, inode) in private.iter().zip(before) {
            assert_ne!(inode_of(path), inode, "{} replaced", path.display());
            assert_eq!(mode_of(path), 0o600, "{} stays private", path.display());
        }
    }

    /// Make the file at `path` impossible to replace — for root too — while
    /// it still reads: it moves to the longest name a file can have, which
    /// leaves no room for a temp file's name beside it, and a link at `path`
    /// points there. A copy of the library's `fsutil::testing::unreplaceable`,
    /// which this crate's tests cannot see.
    fn unreplaceable(path: &Path) {
        let real = path.with_file_name("x".repeat(255));
        std::fs::rename(path, &real).unwrap();
        std::os::unix::fs::symlink(&real, path).unwrap();
    }

    #[test]
    fn an_install_that_cannot_write_a_file_names_it_once_and_leaves_the_old_one() {
        let dir = tempfile::tempdir().unwrap();
        let config = valid_config(dir.path());
        let (config_path, manifest_path) = install_config_into(&config, dir.path());
        let btrbk = dir.path().join("etc/btrbk/btrbk.conf");
        std::fs::write(&btrbk, "# the old btrbk.conf\n").unwrap();
        unreplaceable(&btrbk);

        let err = install_to_prefix(&config, dir.path(), &config_path, &manifest_path)
            .unwrap_err()
            .to_string();

        assert!(
            err.starts_with(&format!("cannot write {}: ", btrbk.display())),
            "{err}"
        );
        assert_eq!(
            err.matches(&btrbk.display().to_string()).count(),
            1,
            "{err}"
        );
        assert_eq!(
            std::fs::read_to_string(&btrbk).unwrap(),
            "# the old btrbk.conf\n"
        );
    }
    // -----------------------------------------------------------------
    // bd DAS-Backup-Manager-6wt fix round 4 — `btrdasd setup` end to end
    // through `dispatch`: every writing mode refuses with 75 and writes
    // nothing while either lock is held, asks its questions before it takes
    // them, says a refusal on stderr; `--check` takes no lock at all
    // -----------------------------------------------------------------

    use crate::setup::{SetupArgs, SetupHost, dispatch};

    fn setup_args(flags: &[&str]) -> SetupArgs {
        let mut a = SetupArgs {
            modify: false,
            upgrade: false,
            uninstall: false,
            keep_config: false,
            uninstall_all: false,
            check: false,
            force: false,
        };
        for flag in flags {
            match *flag {
                "modify" => a.modify = true,
                "upgrade" => a.upgrade = true,
                "uninstall" => a.uninstall = true,
                "uninstall_all" => a.uninstall_all = true,
                "check" => a.check = true,
                "force" => a.force = true,
                other => panic!("unknown flag {other}"),
            }
        }
        a
    }

    /// What one `dispatch` run on an installed tree did.
    struct Dispatched {
        outcome: Result<SetupOutcome, String>,
        /// Each step, with the locks as a job asking for them then would find
        /// them.
        steps: Vec<String>,
        /// Lines on stdout, and on stderr.
        said: Vec<String>,
        warned: Vec<String>,
        /// Every file the run changed: since it started, and since the wizard
        /// returned.
        changed: Vec<PathBuf>,
        changed_after_wizard: Vec<PathBuf>,
        locks_after: String,
        record_after: String,
        /// The scrub singleton once it returned, and the backup singleton's
        /// record.
        scrub_after: &'static str,
        backup_record_after: String,
        config_path: PathBuf,
        /// `config.toml` once it returned, if there was one.
        config_after: Option<Config>,
    }

    /// Run `btrdasd setup <flags>` through `dispatch` on the tree an install
    /// left — a database beside it, every file dated long ago — while
    /// `holding` hold their locks, the wizard returning the config it was
    /// given (or a fresh one), the operator answering "yes" to removing the
    /// database. With `edit_during_wizard`, something else rewrites
    /// `config.toml` while the wizard is open.
    fn dispatch_on_installed_tree(
        flags: &[&str],
        holding: &[Holding],
        edit_during_wizard: bool,
    ) -> Dispatched {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path();
        let config = valid_config(base);
        let (config_path, manifest_path) = install_config_into(&config, base);
        std::fs::write(&config.general.db_path, "index").unwrap();
        date_back(base);
        let before = tree(base);
        let after_wizard = std::cell::RefCell::new(None);

        let locks = ScratchLocks::new();
        let _backup = holding
            .contains(&Holding::Backup)
            .then(|| locks.hold_backup());
        let _scrub = holding
            .contains(&Holding::Maintenance)
            .then(|| locks.hold_maintenance());
        let _pass = holding
            .contains(&Holding::ScrubPass)
            .then(|| locks.hold_scrub_pass());

        let steps = std::cell::RefCell::new(Vec::new());
        let step = |name: &str| {
            steps
                .borrow_mut()
                .push(format!("{name} ({})", locks.state()))
        };
        let systemctl = FakeSystemctl::new(&[]);
        let check = || -> Result<(), Box<dyn std::error::Error>> {
            step("check");
            Ok(())
        };
        let install = |config: &Config, _: &SetupLocks| -> Result<(), Box<dyn std::error::Error>> {
            step("install");
            install_to_prefix(config, base, &config_path, &manifest_path)
        };
        let uninstall =
            |remove_db: bool, _: bool, _: &SetupLocks| -> Result<(), Box<dyn std::error::Error>> {
                step(&format!("uninstall remove_db={remove_db}"));
                uninstall_with(
                    &config_path,
                    &manifest_path,
                    remove_db,
                    &units_dir(base),
                    &|a| systemctl.run(a),
                )
            };
        let uninstall_all =
            |remove_db: bool, _: &SetupLocks| -> Result<(), Box<dyn std::error::Error>> {
                step(&format!("uninstall-all remove_db={remove_db}"));
                uninstall_all_with(base, &config_path, &manifest_path, remove_db, &|a| {
                    systemctl.run(a)
                })
            };
        let active_state = || Ok("active".to_string());
        let restart = |args: &[&str]| {
            step(&format!("systemctl {}", args.join(" ")));
            Ok(())
        };
        let retire = |_: &mut dyn FnMut(String)| -> Result<(), String> {
            step("retire");
            Ok(())
        };
        let upgrade = |site: &SetupLockSite,
                       config_path: &Path,
                       say: &mut dyn FnMut(String),
                       warn: &mut dyn FnMut(String)| {
            upgrade_with(
                site,
                config_path,
                &UpgradeHost {
                    relay_up: &|_| true,
                    retire: &retire,
                    install: &install,
                    helper: HelperHost {
                        active_state: &active_state,
                        refuses_manual_stop: &|| Ok("no".to_string()),
                        systemctl: &restart,
                    },
                },
                say,
                warn,
            )
        };
        let wizard = |existing: Option<Config>| -> Result<Config, Box<dyn std::error::Error>> {
            step("wizard");
            if edit_during_wizard {
                // Another writer — the GUI's ConfigSet, a subvol sync — while
                // the wizard is open.
                let mut theirs = Config::load(&config_path)?;
                theirs.schedule.incremental = "04:15".to_string();
                theirs.save(&config_path)?;
            }
            *after_wizard.borrow_mut() = Some(tree(base));
            Ok(existing.unwrap_or_else(|| valid_config(base)))
        };
        let ask_remove_db = || -> Result<bool, Box<dyn std::error::Error>> {
            step("ask: also remove the database?");
            Ok(true)
        };
        let host = SetupHost {
            site: SetupLockSite {
                backup: locks.site.backup.clone(),
                scrub: locks.site.scrub.clone(),
                maintenance: locks.site.maintenance.clone(),
            },
            check: &check,
            install: &install,
            uninstall: &uninstall,
            uninstall_all: &uninstall_all,
            upgrade: &upgrade,
            wizard: &wizard,
            ask_remove_db: &ask_remove_db,
            // These cases are about what a refusal leaves behind: none waits.
            ask_retry: &|_| false,
        };

        let mut said = Vec::new();
        let mut warned = Vec::new();
        let outcome = dispatch(
            &setup_args(flags),
            &config_path,
            &host,
            &mut |line| said.push(line),
            &mut |line| warned.push(line),
        )
        .map_err(|e| e.to_string());

        let now = tree(base);
        let after_wizard = after_wizard.into_inner().unwrap_or_else(|| before.clone());
        Dispatched {
            outcome,
            steps: steps.into_inner(),
            said,
            warned,
            changed: changed(&before, &now),
            changed_after_wizard: changed(&after_wizard, &now),
            locks_after: locks.state(),
            record_after: locks.record(),
            scrub_after: locks.scrub_state(),
            backup_record_after: std::fs::read_to_string(&locks.site.backup).unwrap_or_default(),
            config_after: Config::load(&config_path).ok(),
            config_path,
        }
    }

    /// Every way to ask `btrdasd setup` to write or remove installed files.
    const WRITING_MODES: [&[&str]; 9] = [
        &[],
        &["modify"],
        &["force"],
        &["upgrade"],
        &["upgrade", "force"],
        &["uninstall"],
        &["uninstall", "force"],
        &["uninstall_all"],
        &["uninstall_all", "force"],
    ];

    /// The questions `flags` asks before it takes any lock.
    fn questions(flags: &[&str]) -> Vec<&'static str> {
        let forced = flags.contains(&"force");
        if flags.contains(&"upgrade") || flags == ["force"] {
            vec![]
        } else if flags.contains(&"uninstall") || flags.contains(&"uninstall_all") {
            if forced {
                vec![]
            } else {
                vec!["ask: also remove the database?"]
            }
        } else {
            vec!["wizard"]
        }
    }

    #[test]
    fn every_writing_mode_refuses_with_75_and_writes_nothing_while_either_lock_is_held() {
        let pid = std::process::id();
        for (holding, state) in [
            (Holding::Backup, "backup held, maintenance free"),
            (Holding::Maintenance, "backup free, maintenance held"),
        ] {
            for flags in WRITING_MODES {
                let case = format!("{flags:?} while {holding:?} holds its lock");
                let run = dispatch_on_installed_tree(flags, &[holding], false);

                assert_eq!(run.outcome, Ok(SetupOutcome::Refused), "{case}");
                assert_eq!(exit_status(SetupOutcome::Refused), 75);
                assert_eq!(run.changed, Vec::<PathBuf>::new(), "{case}");
                // The questions came first, with setup holding nothing; then
                // nothing else ran.
                let asked: Vec<String> = questions(flags)
                    .iter()
                    .map(|q| format!("{q} ({state})"))
                    .collect();
                assert_eq!(run.steps, asked, "{case}");
                assert_eq!(run.warned.len(), 1, "{case}: {:?}", run.warned);
                assert!(
                    run.warned[0].starts_with("Refused, nothing written or removed: "),
                    "{case}: {:?}",
                    run.warned
                );
                assert!(
                    !run.said.iter().any(|l| l.contains("Refused")),
                    "{case}: a refusal goes to stderr, not stdout: {:?}",
                    run.said
                );
                assert_eq!(run.locks_after, state, "{case}: setup holds nothing after");
                if holding == Holding::Maintenance {
                    assert_eq!(
                        run.record_after,
                        format!("btrdasd scrub run pid {pid}\n"),
                        "{case}: the holder's record is untouched"
                    );
                }
            }
        }
    }

    /// su1b.2 A4: a scrub pass holding only its singleton — waiting for the
    /// maintenance lock, or yielded to a backup — holds no maintenance lock,
    /// yet runs the installed files: every writing mode refuses, 75, and
    /// leaves the backup singleton free with its record emptied.
    #[test]
    fn every_writing_mode_refuses_with_75_and_writes_nothing_while_a_scrub_pass_is_alive() {
        for flags in WRITING_MODES {
            let case = format!("{flags:?} while a scrub pass holds its singleton");
            let run = dispatch_on_installed_tree(flags, &[Holding::ScrubPass], false);

            assert_eq!(run.outcome, Ok(SetupOutcome::Refused), "{case}");
            assert_eq!(exit_status(SetupOutcome::Refused), 75);
            assert_eq!(run.changed, Vec::<PathBuf>::new(), "{case}");
            let asked: Vec<String> = questions(flags)
                .iter()
                .map(|q| format!("{q} ({BOTH_FREE})"))
                .collect();
            assert_eq!(run.steps, asked, "{case}: nothing ran after the questions");
            assert_eq!(run.warned.len(), 1, "{case}: {:?}", run.warned);
            assert!(
                run.warned[0]
                    .starts_with("Refused, nothing written or removed: the scrub singleton "),
                "{case}: {:?}",
                run.warned
            );
            assert!(
                !run.said.iter().any(|l| l.contains("Refused")),
                "{case}: a refusal goes to stderr: {:?}",
                run.said
            );
            assert_eq!(run.locks_after, BOTH_FREE, "{case}: setup holds nothing");
            assert_eq!(
                run.scrub_after, "held",
                "{case}: the pass keeps its singleton"
            );
            assert_eq!(
                run.backup_record_after, "",
                "{case}: the singleton setup let go carries no stale setup record"
            );
        }
    }

    #[test]
    fn every_writing_mode_asks_first_then_writes_under_both_locks_and_lets_them_go() {
        for flags in WRITING_MODES {
            let case = format!("{flags:?}");
            let run = dispatch_on_installed_tree(flags, &[], false);

            assert_eq!(run.outcome, Ok(SetupOutcome::Done), "{case}");
            assert_eq!(exit_status(SetupOutcome::Done), 0);
            let mut expected: Vec<String> = questions(flags)
                .iter()
                .map(|q| format!("{q} ({BOTH_FREE})"))
                .collect();
            let forced = flags.contains(&"force");
            expected.extend(
                match flags.first().copied() {
                    Some("upgrade") => vec![
                        "retire".to_string(),
                        "install".to_string(),
                        "systemctl try-restart btrdasd-helper.service".to_string(),
                    ],
                    Some("uninstall") => vec![format!("uninstall remove_db={}", !forced)],
                    Some("uninstall_all") => vec![format!("uninstall-all remove_db={}", !forced)],
                    _ => vec!["install".to_string()],
                }
                .into_iter()
                .map(|s| format!("{s} ({BOTH_HELD})")),
            );
            assert_eq!(run.steps, expected, "{case}");
            assert!(!run.changed.is_empty(), "{case}: nothing written");
            assert_eq!(run.warned, Vec::<String>::new(), "{case}");
            assert_eq!(run.locks_after, BOTH_FREE, "{case}");
            assert_eq!(run.record_after, "", "{case}");
        }
    }

    #[test]
    fn check_takes_no_lock_and_runs_while_both_are_held() {
        let pid = std::process::id();
        for flags in [&["check"][..], &["check", "upgrade", "force"]] {
            // Free: it runs with both still free — setup took neither.
            let run = dispatch_on_installed_tree(flags, &[], false);
            assert_eq!(run.outcome, Ok(SetupOutcome::Done), "{flags:?}");
            assert_eq!(run.steps, vec![format!("check ({BOTH_FREE})")], "{flags:?}");

            // Both held by others: it still runs, and changes nothing.
            let run = dispatch_on_installed_tree(
                flags,
                &[Holding::Backup, Holding::Maintenance, Holding::ScrubPass],
                false,
            );
            assert_eq!(run.outcome, Ok(SetupOutcome::Done), "{flags:?}");
            assert_eq!(exit_status(SetupOutcome::Done), 0);
            assert_eq!(run.steps, vec![format!("check ({BOTH_HELD})")], "{flags:?}");
            assert_eq!(run.warned, Vec::<String>::new(), "{flags:?}");
            assert_eq!(run.changed, Vec::<PathBuf>::new(), "{flags:?}");
            assert_eq!(
                run.record_after,
                format!("btrdasd scrub run pid {pid}\n"),
                "{flags:?}"
            );
        }
    }

    #[test]
    fn modify_writes_nothing_when_config_toml_changed_while_the_wizard_was_open() {
        let run = dispatch_on_installed_tree(&["modify"], &[], true);

        assert_eq!(run.outcome, Ok(SetupOutcome::Refused));
        assert_eq!(exit_status(SetupOutcome::Refused), 75);
        assert_eq!(
            run.steps,
            vec![format!("wizard ({BOTH_FREE})")],
            "nothing installed over the other writer's change"
        );
        assert_eq!(
            run.changed_after_wizard,
            Vec::<PathBuf>::new(),
            "setup wrote nothing after the wizard"
        );
        assert_eq!(
            run.warned,
            vec![format!(
                "Refused, nothing written or removed: {} changed while the wizard was open — \
                 something else wrote it after --modify read it. Run setup --modify again to \
                 start from it as it is now (exit 75).",
                run.config_path.display()
            )]
        );
        assert_eq!(run.locks_after, BOTH_FREE, "taken to compare, then let go");
        assert_eq!(
            run.config_after.expect("config.toml").schedule.incremental,
            "04:15",
            "the other writer's change stands"
        );
    }

    /// `check` hands every report line to its caller, and a configuration it
    /// cannot read as TOML is an error, not a finished check.
    #[test]
    fn check_with_says_its_report_and_fails_on_an_unparsable_config() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.toml");
        let manifest = dir.path().join("manifest");
        let probes = CheckProbes {
            relay_up: &|_| false,
            export_db: &|| Err("not read".to_string()),
            io_rule: &|| Err("not read".to_string()),
            active_scheduler: &|_| Err("not read".to_string()),
            scrub_unit: &|| Err("not read".to_string()),
            dependencies: &|_| Vec::new(),
        };
        let mut said = Vec::new();

        check_with(&config, &manifest, &probes, &mut |l| said.push(l)).unwrap();
        assert!(
            said.iter().any(|l| l.contains("Config not found")),
            "{said:?}"
        );

        std::fs::write(&config, "not = [toml").unwrap();
        assert!(check_with(&config, &manifest, &probes, &mut |_| {}).is_err());
    }
}
