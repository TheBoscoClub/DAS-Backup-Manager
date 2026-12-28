//! The scheduled half of the recovery-drive panel: the unit files a schedule
//! is made of, whether one may be made, and what became of it. Pure, as
//! `panel` is; `panel` re-exports what the helper and `setup` use.
use std::path::Path;

use serde_json::Value;

use super::panel::{PanelReads, Schedule, UnitFacts, unattended_possible};
use crate::config::Config;
use crate::recovery_os::StoredState;

/// Every schedule unit's name starts with this.
pub const UNIT_PREFIX: &str = "das-recovery-os-update-";
/// Where the helper writes the schedule units, and uninstall removes them.
pub const UNIT_DIR: &str = "/etc/systemd/system";

/// The lock wait every scheduled session asks of the script, in MINUTES
/// (`--wait-lock <minutes>`): 3 hours, room for a backup that overran.
const SCHEDULE_WAIT_LOCK_MIN: u32 = 180;
/// How far in the future a schedule must be, in seconds: time for the
/// helper to write, reload and arm it before it is due.
pub const SCHEDULE_MIN_LEAD: i64 = 120;

/// The unit name without its suffix: one label is that drive's schedule,
/// two are the pair's (`…-both`).
pub fn unit_base(labels: &[String]) -> String {
    match labels {
        [one] => format!("{UNIT_PREFIX}{one}"),
        _ => format!("{UNIT_PREFIX}both"),
    }
}

/// The service a schedule runs: `<script> session <labels> [--mode m]
/// --unattended --wait-lock 180`, a oneshot whose every reported outcome is a
/// success to systemd, so cachyos-sentinel never sees it `failed` and never
/// restarts it.
///
/// This unit, not the helper, is what keeps a schedule from colliding with a
/// session already running (a Now session, or the other drive's schedule):
/// the helper cannot see a timer fire, but the script it starts takes the
/// maintenance lock, waits at most 180 minutes (3 hours) for it
/// (`--wait-lock 180`) and refuses — exit 1, written to its journal — when
/// it is still held.
pub fn render_service(labels: &[String], mode: Option<&str>, script: &Path) -> String {
    let mut exec = format!("{} session {}", script.display(), labels.join(" "));
    if let Some(m) = mode {
        exec.push_str(&format!(" --mode {m}"));
    }
    exec.push_str(&format!(
        " --unattended --wait-lock {SCHEDULE_WAIT_LOCK_MIN}"
    ));
    format!(
        "[Unit]
Description=Scheduled update of the recovery drive OS: {labels}
Documentation=man:btrdasd(1)
Wants=network-online.target
After=network-online.target libvirtd.service
# Written by btrdasd-helper (RecoveryOsScheduleSet); removed when cleared or by uninstall.

[Service]
Type=oneshot
# Every outcome the driver reports (1 refused, 3/4 kept, 5 warnings, 6 guard, 7 stopped) travels by
# its history, summary and journal. None may leave this unit failed: cachyos-sentinel restarts
# failed units, and a restarted VM session is what must never happen unasked.
SuccessExitStatus=1 3 4 5 6 7
ExecStart={exec}
",
        labels = labels.join(" ")
    )
}

/// The one-shot timer for a schedule at `at_epoch`, written in the host's
/// local time (systemd reads a zone-less `OnCalendar=` as local).
/// `Persistent=false`: a time that passed while the host was off is
/// `missed`, never run at the next boot. `at_epoch` must be one
/// [`validate_schedule`] accepted (it refuses a time the C library cannot
/// write as a local time).
pub fn render_timer(labels: &[String], at_epoch: i64) -> String {
    let local = crate::caldate::local_datetime(at_epoch)
        .expect("validate_schedule refuses an epoch that has no local time");
    format!(
        "[Unit]
Description=Scheduled update of the recovery drive OS: {labels}
# Written by btrdasd-helper (RecoveryOsScheduleSet); removed when cleared or by uninstall.

[Timer]
OnCalendar={local}
Persistent=false
Unit={base}.service

[Install]
WantedBy=timers.target
",
        labels = labels.join(" "),
        base = unit_base(labels)
    )
}

/// The `--mode` an `ExecStart=` passes, if any.
fn mode_of(exec_start: &str) -> Option<String> {
    let mut words = exec_start.split_whitespace();
    words.find(|w| *w == "--mode")?;
    words.next().map(str::to_string)
}

/// `epoch` as local time for a sentence; the epoch itself when it has none.
fn local_words(epoch: i64) -> String {
    crate::caldate::local_datetime(epoch).unwrap_or_else(|| format!("epoch {epoch}"))
}

/// How long after its `OnCalendar=` time a scheduled session can have taken
/// the lock, in seconds: the lock wait it asks for, plus 10 minutes for the
/// script's start and its checks. Used only when the trigger time itself is
/// gone (the host restarted since).
const SCHEDULE_START_WINDOW: i64 = SCHEDULE_WAIT_LOCK_MIN as i64 * 60 + 600;

/// The earliest-starting history line that started inside `[from, to]` (`to`
/// `None`: no upper bound) — searched through the whole history, so a later
/// session's line never hides this one; with `unattended_only`, a line of an
/// unattended session only.
fn line_in<'a>(
    history: &[&'a Value],
    from: i64,
    to: Option<i64>,
    unattended_only: bool,
) -> Option<&'a Value> {
    let start_of = |h: &&Value| h.get("start").and_then(Value::as_i64);
    let lines = history.iter().copied().filter(|h| {
        start_of(h).is_some_and(|start| start >= from && to.is_none_or(|to| start <= to))
            && (!unattended_only || h.get("unattended").and_then(Value::as_bool) == Some(true))
    });
    match to {
        // A bounded window is the service's own run: every line inside it is
        // this firing's, and a two-drive run writes one per drive. The worst
        // outcome is the one to show (a clean A must not hide a failed B);
        // among equals, the earliest.
        Some(_) => lines.min_by_key(|h| (clean(h), start_of(h))),
        // Open-ended (no exec readings of this firing): the earliest line
        // after the trigger is this firing's; a later session's is not.
        None => lines.min_by_key(start_of),
    }
}

/// `true` only for a line that recorded exit status 0; a missing exit
/// counts as not clean (cautious).
fn clean(h: &Value) -> bool {
    h.get("exit").and_then(Value::as_i64) == Some(0)
}

/// Whether a service in `active_state` is running, for a schedule.
fn service_running(active_state: &str) -> bool {
    matches!(
        active_state,
        "active" | "activating" | "deactivating" | "reloading"
    )
}

/// A history line's `<outcome> (exit <n>)`.
fn outcome_words(h: &Value) -> String {
    let outcome = h
        .get("outcome")
        .and_then(Value::as_str)
        .unwrap_or("an outcome the history does not name");
    match h.get("exit").and_then(Value::as_i64) {
        Some(code) => format!("{outcome} (exit {code})"),
        None => format!("{outcome} (exit status not recorded)"),
    }
}

/// The service's journal lines for a sentence.
fn journal_words(service: &UnitFacts) -> String {
    if service.last_journal.is_empty() {
        "the journal holds no line from it".to_string()
    } else {
        service.last_journal.join(" / ")
    }
}

/// What a schedule's unit pair says, in the precedence that is true of it:
/// **running** (the service is active, activating, deactivating or
/// reloading); **pending** (the timer has a next elapse — it comes before
/// fired, so a timer that also still shows an earlier trigger reads as what
/// it will do next); **fired** (the timer triggered: the detail is the
/// `<outcome> (exit <n>)` of the worst-outcome (then earliest) history line that started inside
/// the service's run — at or after the trigger and the run's start, not after
/// its end — else `refused: <the service's journal lines>`, since a session
/// that wrote no history line never took the lock; with the history
/// unreadable, `outcome unknown: the history cannot be read`); **missed**
/// (anything else). `history` is the drive's (or both drives') history lines,
/// searched whole, or why the history cannot be read.
///
/// `Persistent=false` keeps the trigger time only in memory, so after a
/// restart of the host a timer that fired reads like one that never did:
/// active, no next elapse, no trigger. Such a timer is **fired** when a
/// history line of an unattended session started inside
/// [`SCHEDULE_START_WINDOW`] after its `OnCalendar=` time ("ran before the
/// host restarted"), or when the service's journal since that time holds a
/// line (`refused:`); otherwise it is **missed**, worded as what cannot be
/// told apart: missed, or fired before a restart. `unit` is left for the
/// caller to name.
pub fn schedule_state(
    timer: &UnitFacts,
    service: &UnitFacts,
    history: Result<&[&Value], &str>,
    now_epoch: i64,
) -> Schedule {
    let at_epoch = timer
        .on_calendar
        .as_deref()
        .and_then(crate::caldate::local_epoch);
    let when = timer
        .on_calendar
        .clone()
        .unwrap_or_else(|| "a time that cannot be read from the timer".to_string());
    let (state, detail) = if service_running(&service.active_state) {
        let since = match service.exec_main_start_epoch {
            Some(e) => format!("since {}", local_words(e)),
            None => "(its start time cannot be read)".to_string(),
        };
        (
            "running",
            format!("The scheduled session is running {since}."),
        )
    } else if let Some(next) = timer.next_elapse_epoch {
        let due = if next <= now_epoch { " (due now)" } else { "" };
        (
            "pending",
            format!(
                "The session will run unattended at {}{due}.",
                local_words(next)
            ),
        )
    } else if let Some(trigger) = timer.last_trigger_epoch {
        // The service's run bounds the line: one that started after the run
        // ended is a later session's (a Now session, say), not this
        // firing's. Exec readings older than the trigger are an earlier
        // run's and bound nothing.
        let (from, to) = match service.exec_main_start_epoch {
            Some(start) if start >= trigger => (start, service.exec_main_exit_epoch),
            _ => (trigger, None),
        };
        let fired_at = local_words(trigger);
        let detail = match history {
            Err(e) => {
                format!("outcome unknown: the history cannot be read ({e}); fired at {fired_at}")
            }
            Ok(history) => match line_in(history, from, to, false) {
                Some(h) => outcome_words(h),
                None => {
                    let result = service.result.as_deref().unwrap_or("unknown");
                    let status = service
                        .exec_main_status
                        .map_or_else(|| "unknown".to_string(), |s| s.to_string());
                    format!(
                        "refused: {} (fired at {fired_at}; the session wrote no history line; unit result {result}, exit status {status})",
                        journal_words(service)
                    )
                }
            },
        };
        ("fired", detail)
    } else if timer.active_state == "active" {
        // No trigger: never fired, or fired before the host restarted.
        let ran = match (&history, at_epoch) {
            (Ok(history), Some(at)) => line_in(history, at, Some(at + SCHEDULE_START_WINDOW), true),
            _ => None,
        };
        let restart = "the trigger time is not kept across a restart of the host";
        if let Some(h) = ran {
            (
                "fired",
                format!("ran before the host restarted: {}", outcome_words(h)),
            )
        } else if !service.last_journal.is_empty() {
            let detail = match history {
                Err(e) => format!(
                    "outcome unknown: the history cannot be read ({e}); it fired before the host restarted ({restart}): {}",
                    journal_words(service)
                ),
                Ok(_) => format!(
                    "refused: {} (fired after {when}, before the host restarted — {restart}; the session wrote no history line)",
                    journal_words(service)
                ),
            };
            ("fired", detail)
        } else {
            let unread = match history {
                Err(e) => format!(" The history cannot be read ({e})."),
                Ok(_) => String::new(),
            };
            (
                "missed",
                format!(
                    "The time {when} passed and no session of it is recorded: missed (the host was off, or asleep), or fired before a restart ({restart}); it will not run until it is scheduled again.{unread}"
                ),
            )
        }
    } else {
        (
            "missed",
            format!(
                "The timer for {when} is {} and never fired; it will not run until it is scheduled again.",
                if timer.active_state.is_empty() {
                    "in a state systemctl did not name"
                } else {
                    timer.active_state.as_str()
                }
            ),
        )
    };
    Schedule {
        unit: String::new(),
        at_epoch,
        mode: service.exec_start.as_deref().and_then(mode_of),
        state: state.to_string(),
        detail,
    }
}

/// Whether a schedule for `labels` at `at_epoch` may be written. Refused:
/// anything [`SessionRequest::validate`](super::session::SessionRequest::validate)
/// refuses; a label that cannot name a unit (only `A-Za-z0-9._-`, and not
/// `both`); a time less than [`SCHEDULE_MIN_LEAD`] seconds ahead, or one with
/// no local time; any drive whose record does not admit an unattended
/// session ([`unattended_possible`], with its reason); and a drive already in
/// the other kind of schedule — `existing` holds the unit bases that exist
/// now; the same kind is replaced, not refused.
pub fn validate_schedule(
    cfg: &Config,
    state: &StoredState,
    labels: &[String],
    at_epoch: i64,
    mode: Option<&str>,
    now_epoch: i64,
    existing: &[String],
) -> Result<(), String> {
    super::session::SessionRequest {
        labels: labels.to_vec(),
        unattended: true,
        mode: mode.map(str::to_string),
        accept_boot_record_risk: false,
    }
    .validate(cfg)?;
    for label in labels {
        if label == "both"
            || !label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        {
            return Err(format!(
                "{label} cannot name a schedule unit (only letters, digits, '.', '_' and '-', and not \"both\")"
            ));
        }
    }
    if at_epoch < now_epoch + SCHEDULE_MIN_LEAD {
        return Err(format!(
            "the time must be in the future by at least {SCHEDULE_MIN_LEAD} seconds ({} is {} seconds from now)",
            local_words(at_epoch),
            at_epoch - now_epoch
        ));
    }
    if crate::caldate::local_datetime(at_epoch).is_none() {
        return Err(format!(
            "epoch {at_epoch} cannot be written as a local time"
        ));
    }
    for label in labels {
        let Some(target) = cfg.targets.iter().find(|t| &t.label == label) else {
            return Err(format!("{label} is not in the configuration"));
        };
        unattended_possible(target, state, state.drives.get(label))
            .map_err(|why| format!("a scheduled session is always unattended, and {why}"))?;
    }
    let both = format!("{UNIT_PREFIX}both");
    if labels.len() == 1 {
        if existing.contains(&both) {
            return Err(format!(
                "{} is already in the schedule for both drives ({both}); clear it first",
                labels[0]
            ));
        }
    } else {
        for label in labels {
            let own = format!("{UNIT_PREFIX}{label}");
            if existing.contains(&own) {
                return Err(format!(
                    "{label} already has a schedule of its own ({own}); clear it first"
                ));
            }
        }
    }
    Ok(())
}

/// One schedule as the panel shows it: `(schedule, error)`. No timer unit is
/// no schedule, and that is a reading; a unit that cannot be read is an
/// error, never "no schedule". The service's journal is read only when the
/// schedule is neither running nor pending — since the trigger, or with none
/// its `OnCalendar=` time — and a journal that cannot be read is an error too.
pub(super) fn schedule_of(
    base: &str,
    history: Result<&[&Value], &str>,
    now_epoch: i64,
    reads: &dyn PanelReads,
) -> (Option<Schedule>, Option<String>) {
    let timer_name = format!("{base}.timer");
    let timer = match reads.unit(&timer_name) {
        Ok(t) => t,
        Err(e) => return (None, Some(format!("{timer_name} cannot be read: {e}"))),
    };
    if !timer.exists {
        return (None, None);
    }
    let service_name = format!("{base}.service");
    let mut service = match reads.unit(&service_name) {
        Ok(s) => s,
        Err(e) => return (None, Some(format!("{service_name} cannot be read: {e}"))),
    };
    let settled = timer.next_elapse_epoch.is_none() && !service_running(&service.active_state);
    let since = timer.last_trigger_epoch.or_else(|| {
        timer
            .on_calendar
            .as_deref()
            .and_then(crate::caldate::local_epoch)
    });
    if settled && let Some(since) = since {
        match reads.journal(&service_name, since) {
            Ok(lines) => service.last_journal = lines,
            Err(e) => {
                return (
                    None,
                    Some(format!("{service_name}'s journal cannot be read: {e}")),
                );
            }
        }
    }
    let mut s = schedule_state(&timer, &service, history, now_epoch);
    s.unit = timer_name;
    (Some(s), None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recovery_os::BootVerdict;
    use crate::recovery_os::panel::tests::*;
    use serde_json::json;

    #[test]
    fn the_service_unit_runs_the_script_unattended_waits_for_the_lock_and_never_lands_failed() {
        let s = render_service(
            &["system-recovery-A-2tb".into()],
            None,
            Path::new("/usr/lib/das-backup/recovery-os-vm.sh"),
        );
        assert!(s.contains("ExecStart=/usr/lib/das-backup/recovery-os-vm.sh session system-recovery-A-2tb --unattended --wait-lock 180\n"), "{s}");
        assert!(
            s.contains("\nType=oneshot\n") && s.contains("\nSuccessExitStatus=1 3 4 5 6 7\n"),
            "{s}"
        );
        assert!(
            !s.contains("Restart="),
            "sentinel must never see this unit failed, and systemd must never restart it"
        );
        assert!(
            s.contains("After=network-online.target libvirtd.service\n")
                && s.contains("Wants=network-online.target\n")
        );
        let both = render_service(
            &[
                "system-recovery-A-2tb".into(),
                "system-recovery-B-2tb".into(),
            ],
            Some("parallel"),
            Path::new("/x.sh"),
        );
        assert!(both.contains("ExecStart=/x.sh session system-recovery-A-2tb system-recovery-B-2tb --mode parallel --unattended --wait-lock 180\n"));
    }

    #[test]
    fn the_timer_is_one_shot_local_time_and_not_persistent() {
        let t = render_timer(&["system-recovery-A-2tb".into()], 1791500000); // 2026-10-08 17:53:20 at UTC-5
        // The brief pinned "2026-10-08 17:53:20", true only at UTC-5;
        // the system `date` is the oracle for the zone the test runs in.
        let out = std::process::Command::new("date")
            .args(["-d", "@1791500000", "+%F %T"])
            .output()
            .unwrap();
        let local = String::from_utf8(out.stdout).unwrap().trim().to_string();
        assert!(t.contains(&format!("OnCalendar={local}\n")), "{t}");
        assert!(
            t.contains("Persistent=false\n")
                && t.contains("Unit=das-recovery-os-update-system-recovery-A-2tb.service\n")
                && t.contains("WantedBy=timers.target\n")
        );
    }

    #[test]
    fn a_timer_whose_time_passed_without_a_trigger_reads_missed() {
        let timer = UnitFacts {
            exists: true,
            active_state: "active".into(),
            next_elapse_epoch: None,
            last_trigger_epoch: None,
            on_calendar: Some("2026-10-08 03:00:00".into()),
            ..Default::default()
        };
        let service = UnitFacts {
            exists: true,
            active_state: "inactive".into(),
            ..Default::default()
        };
        let s = schedule_state(&timer, &service, Ok(&[]), 1791500000);
        assert_eq!(s.state, "missed");
        assert!(s.detail.contains("2026-10-08 03:00:00"));
    }

    #[test]
    fn a_fired_schedule_with_no_history_line_reads_the_units_result() {
        let timer = UnitFacts {
            exists: true,
            active_state: "active".into(),
            last_trigger_epoch: Some(1791490000),
            ..Default::default()
        };
        let service = UnitFacts {
            exists: true,
            active_state: "inactive".into(),
            result: Some("success".into()),
            exec_main_status: Some(1),
            last_journal: vec!["refuse: the boot record says btrbk will run".into()],
            ..Default::default()
        };
        let s = schedule_state(&timer, &service, Ok(&[]), 1791500000);
        assert_eq!(s.state, "fired");
        assert!(s.detail.starts_with("refused:"), "{}", s.detail);
        assert!(s.detail.contains("will run"));
        let newer = serde_json::json!({"start": 1791490100, "outcome": "clean", "exit": 0});
        let s = schedule_state(&timer, &service, Ok(&[&newer]), 1791500000);
        assert_eq!(s.detail, "clean (exit 0)");
        let older = serde_json::json!({"start": 1791000000, "outcome": "clean", "exit": 0});
        assert!(
            schedule_state(&timer, &service, Ok(&[&older]), 1791500000)
                .detail
                .starts_with("refused:"),
            "an older history line is not this firing's"
        );
        let running = UnitFacts {
            exists: true,
            active_state: "activating".into(),
            exec_main_start_epoch: Some(1791499000),
            ..Default::default()
        };
        assert_eq!(
            schedule_state(&timer, &running, Ok(&[]), 1791500000).state,
            "running"
        );
        let pending = UnitFacts {
            exists: true,
            active_state: "active".into(),
            next_elapse_epoch: Some(1791600000),
            ..Default::default()
        };
        assert_eq!(
            schedule_state(&pending, &service, Ok(&[]), 1791500000).state,
            "pending"
        );
    }

    #[test]
    fn a_schedule_that_fired_before_a_restart_of_the_host_never_reads_missed() {
        // After a restart the timer is active with no next elapse and no
        // trigger (Persistent=false keeps it in memory only).
        let at = "2026-10-08 03:00:00";
        let at_epoch = crate::caldate::local_epoch(at).unwrap();
        let timer = UnitFacts {
            exists: true,
            active_state: "active".into(),
            on_calendar: Some(at.into()),
            ..Default::default()
        };
        let idle = UnitFacts {
            exists: true,
            active_state: "inactive".into(),
            ..Default::default()
        };
        let now = at_epoch + 86_400;
        let line = |start: i64, unattended: bool| serde_json::json!({"start": start, "outcome": "clean", "exit": 0, "unattended": unattended});
        // A line of an unattended session after the time: it ran.
        let ran = line(at_epoch + 90, true);
        let s = schedule_state(&timer, &idle, Ok(&[&ran]), now);
        assert_eq!(s.state, "fired", "{}", s.detail);
        assert_eq!(s.detail, "ran before the host restarted: clean (exit 0)");
        // After a three-hour lock wait, still this schedule's.
        let late = line(at_epoch + 180 * 60 + 30, true);
        assert_eq!(
            schedule_state(&timer, &idle, Ok(&[&late]), now).state,
            "fired"
        );
        // An attended session, one before the time, or one long after the
        // window is not this schedule's.
        for other in [
            line(at_epoch + 90, false),
            line(at_epoch - 60, true),
            line(at_epoch + SCHEDULE_START_WINDOW + 1, true),
        ] {
            let s = schedule_state(&timer, &idle, Ok(&[&other]), now);
            assert_eq!(s.state, "missed", "{other}: {}", s.detail);
            assert!(
                s.detail.contains("or fired before a restart"),
                "{}",
                s.detail
            );
        }
        // No history line, but the service logged after the time: it fired
        // and was refused.
        let refused = UnitFacts {
            last_journal: vec!["refuse: the boot record says btrbk will run".into()],
            ..idle.clone()
        };
        let s = schedule_state(&timer, &refused, Ok(&[]), now);
        assert_eq!(s.state, "fired");
        assert!(
            s.detail
                .starts_with("refused: refuse: the boot record says btrbk will run"),
            "{}",
            s.detail
        );
        // The history unreadable is said, never read as "no session".
        let s = schedule_state(&timer, &refused, Err("history: permission denied"), now);
        assert_eq!(s.state, "fired");
        assert!(
            s.detail.starts_with(
                "outcome unknown: the history cannot be read (history: permission denied)"
            ),
            "{}",
            s.detail
        );
        let s = schedule_state(&timer, &idle, Err("history: permission denied"), now);
        assert_eq!(s.state, "missed");
        assert!(
            s.detail
                .ends_with("The history cannot be read (history: permission denied).")
        );
    }

    #[test]
    fn the_start_window_after_a_restart_is_three_hours_ten_minutes_to_the_second() {
        // The window is the 3 h lock wait the unit asks for plus 10 minutes
        // for the script's start. Pinned in absolute seconds, written as
        // hours and minutes, so the constant's own arithmetic is what is
        // tested: a line built from the constant would move with a mutant.
        let window: i64 = (3 * 60 + 10) * 60;
        assert_eq!(SCHEDULE_START_WINDOW, window);
        let at = "2026-10-08 03:00:00";
        let at_epoch = crate::caldate::local_epoch(at).unwrap();
        let timer = UnitFacts {
            exists: true,
            active_state: "active".into(),
            on_calendar: Some(at.into()),
            ..Default::default()
        };
        let idle = UnitFacts {
            exists: true,
            active_state: "inactive".into(),
            ..Default::default()
        };
        let now = at_epoch + 86_400;
        let line = |start: i64| serde_json::json!({"start": start, "outcome": "clean", "exit": 0, "unattended": true});
        let last = line(at_epoch + window);
        let s = schedule_state(&timer, &idle, Ok(&[&last]), now);
        assert_eq!(
            s.state, "fired",
            "the last second of the window: {}",
            s.detail
        );
        let beyond = line(at_epoch + window + 1);
        let s = schedule_state(&timer, &idle, Ok(&[&beyond]), now);
        assert_eq!(s.state, "missed", "one second past it: {}", s.detail);
    }

    #[test]
    fn a_fired_schedules_history_line_is_one_that_started_inside_the_services_run() {
        let timer = UnitFacts {
            exists: true,
            active_state: "active".into(),
            last_trigger_epoch: Some(1_791_490_000),
            ..Default::default()
        };
        // The service ran 1791490001..1791490061 and exited 1 (refused).
        let refused = UnitFacts {
            exists: true,
            active_state: "inactive".into(),
            result: Some("success".into()),
            exec_main_status: Some(1),
            exec_main_start_epoch: Some(1_791_490_001),
            exec_main_exit_epoch: Some(1_791_490_061),
            last_journal: vec!["refuse: the lock is held".into()],
            ..Default::default()
        };
        // A Now session that started after the refused run ended is not it.
        let later_now = serde_json::json!({"start": 1_791_495_000, "outcome": "clean", "exit": 0});
        let s = schedule_state(&timer, &refused, Ok(&[&later_now]), 1_791_500_000);
        assert!(
            s.detail.starts_with("refused: refuse: the lock is held"),
            "{}",
            s.detail
        );
        // A line inside the run is.
        let own = serde_json::json!({"start": 1_791_490_030, "outcome": "kept", "exit": 3});
        assert_eq!(
            schedule_state(&timer, &refused, Ok(&[&own]), 1_791_500_000).detail,
            "kept (exit 3)"
        );
        // Exec readings older than the trigger are an earlier run's: the
        // trigger alone bounds the line.
        let stale = UnitFacts {
            exec_main_start_epoch: Some(1_791_000_000),
            exec_main_exit_epoch: Some(1_791_000_060),
            ..refused.clone()
        };
        assert_eq!(
            schedule_state(&timer, &stale, Ok(&[&later_now]), 1_791_500_000).detail,
            "clean (exit 0)"
        );
        // An unreadable history: the outcome is unknown, never "refused".
        let s = schedule_state(&timer, &refused, Err("cannot read it"), 1_791_500_000);
        assert!(
            s.detail
                .starts_with("outcome unknown: the history cannot be read (cannot read it)"),
            "{}",
            s.detail
        );
    }

    #[test]
    fn the_journal_is_read_since_the_trigger_and_only_for_a_settled_schedule() {
        let base = format!("{UNIT_PREFIX}system-recovery-A-2tb");
        let service = format!("{base}.service");
        let with_timer = |timer: UnitFacts| {
            let mut reads = Scripted::default();
            reads.units.insert(format!("{base}.timer"), Ok(timer));
            reads.units.insert(
                service.clone(),
                Ok(UnitFacts {
                    exists: true,
                    active_state: "inactive".into(),
                    ..Default::default()
                }),
            );
            reads
        };
        let fired = UnitFacts {
            exists: true,
            active_state: "active".into(),
            last_trigger_epoch: Some(1_791_490_000),
            on_calendar: Some("2026-10-08 03:00:00".into()),
            ..Default::default()
        };
        let reads = with_timer(fired.clone());
        let _ = schedule_of(&base, Ok(&[]), 1_791_500_000, &reads);
        assert_eq!(
            *reads.journal_reads.lock().unwrap(),
            vec![(service.clone(), 1_791_490_000)]
        );
        // No trigger (a restart since): since the OnCalendar time.
        let reads = with_timer(UnitFacts {
            last_trigger_epoch: None,
            ..fired.clone()
        });
        let _ = schedule_of(&base, Ok(&[]), 1_791_500_000, &reads);
        assert_eq!(
            *reads.journal_reads.lock().unwrap(),
            vec![(
                service.clone(),
                crate::caldate::local_epoch("2026-10-08 03:00:00").unwrap()
            )]
        );
        // Pending: no journal read.
        let reads = with_timer(UnitFacts {
            next_elapse_epoch: Some(1_791_600_000),
            ..fired.clone()
        });
        let _ = schedule_of(&base, Ok(&[]), 1_791_500_000, &reads);
        assert!(reads.journal_reads.lock().unwrap().is_empty());
        // A journal that cannot be read is an error, never "no lines".
        let mut reads = with_timer(fired);
        reads
            .journals
            .insert(service.clone(), Err("journal: no access".into()));
        let (s, e) = schedule_of(&base, Ok(&[]), 1_791_500_000, &reads);
        assert_eq!(s, None);
        assert!(e.unwrap().contains("journal: no access"));
    }

    #[test]
    fn a_timer_set_again_after_it_fired_reads_pending_and_its_mode_comes_from_the_service() {
        // LastTriggerUSec outlives a re-schedule of the same unit.
        let timer = UnitFacts {
            exists: true,
            active_state: "active".into(),
            last_trigger_epoch: Some(1791490000),
            next_elapse_epoch: Some(1791600000),
            on_calendar: Some("2026-10-08 03:00:00".into()),
            ..Default::default()
        };
        let service = UnitFacts {
            exists: true,
            active_state: "inactive".into(),
            exec_start: Some(
                "/x.sh session a b --mode parallel --unattended --wait-lock 180".into(),
            ),
            ..Default::default()
        };
        let s = schedule_state(&timer, &service, Ok(&[]), 1791500000);
        assert_eq!(s.state, "pending");
        assert_eq!(s.mode.as_deref(), Some("parallel"));
        assert_eq!(
            s.at_epoch,
            crate::caldate::local_epoch("2026-10-08 03:00:00")
        );
        // A time that cannot be read is null, never 0.
        let unread = UnitFacts {
            on_calendar: None,
            ..timer
        };
        assert_eq!(
            schedule_state(&unread, &service, Ok(&[]), 1791500000).at_epoch,
            None
        );
    }

    #[test]
    fn validate_schedule_refuses_the_past_a_will_record_a_mode_for_one_drive_and_a_drive_already_scheduled_the_other_way()
     {
        let cfg = two_mirrors_and_a_primary();
        let b_uuid = "5eed0010-0000-4000-8000-000000000010".to_string();
        let state = state_v(
            4,
            &[
                (
                    "system-recovery-A-2tb",
                    stored_drive(agent_at_boot(), BootVerdict::May, Some(uuid_a())),
                ),
                (
                    "system-recovery-B-2tb",
                    stored_drive(agent_at_boot(), BootVerdict::Will, Some(b_uuid)),
                ),
            ],
        );
        let now = 1_791_500_000;
        let a = vec!["system-recovery-A-2tb".to_string()];
        let ab = vec![
            "system-recovery-A-2tb".to_string(),
            "system-recovery-B-2tb".to_string(),
        ];
        assert_eq!(
            validate_schedule(&cfg, &state, &a, now + 120, None, now, &[]),
            Ok(())
        );
        assert!(
            validate_schedule(&cfg, &state, &a, now + 119, None, now, &[])
                .unwrap_err()
                .contains("120")
        );
        assert!(
            validate_schedule(&cfg, &state, &a, now - 3600, None, now, &[])
                .unwrap_err()
                .contains("future")
        );
        assert!(
            validate_schedule(&cfg, &state, &ab, now + 600, Some("parallel"), now, &[])
                .unwrap_err()
                .contains("will run btrbk")
        );
        assert!(
            validate_schedule(&cfg, &state, &a, now + 600, Some("parallel"), now, &[])
                .unwrap_err()
                .contains("two drives")
        );
        assert!(
            validate_schedule(
                &cfg,
                &state,
                &["primary-22tb".to_string()],
                now + 600,
                None,
                now,
                &[]
            )
            .unwrap_err()
            .contains("not a recovery drive")
        );
        let both = vec![format!("{UNIT_PREFIX}both")];
        assert!(
            validate_schedule(&cfg, &state, &a, now + 600, None, now, &both)
                .unwrap_err()
                .contains("clear it first")
        );
        let per_drive = vec![format!("{UNIT_PREFIX}system-recovery-A-2tb")];
        let mut fixed = state.clone();
        fixed
            .drives
            .get_mut("system-recovery-B-2tb")
            .unwrap()
            .os
            .as_mut()
            .unwrap()
            .btrbk_at_boot
            .verdict = BootVerdict::May;
        assert!(
            validate_schedule(&cfg, &fixed, &ab, now + 600, None, now, &per_drive)
                .unwrap_err()
                .contains("clear it first")
        );
        assert_eq!(
            validate_schedule(
                &cfg,
                &fixed,
                &ab,
                now + 600,
                None,
                now,
                &[format!("{UNIT_PREFIX}both")]
            ),
            Ok(()),
            "the same kind is replaced, not refused"
        );
        assert_eq!(
            unit_base(&a),
            "das-recovery-os-update-system-recovery-A-2tb"
        );
        assert_eq!(unit_base(&ab), "das-recovery-os-update-both");
    }

    #[test]
    fn a_pending_timer_is_due_now_exactly_when_its_next_elapse_is_not_after_now() {
        let now = 1_791_500_000;
        let service = UnitFacts {
            exists: true,
            active_state: "inactive".into(),
            ..Default::default()
        };
        let pending = |next: i64| {
            let timer = UnitFacts {
                exists: true,
                active_state: "active".into(),
                next_elapse_epoch: Some(next),
                ..Default::default()
            };
            schedule_state(&timer, &service, Ok(&[]), now)
        };
        let at = |epoch: i64| crate::caldate::local_datetime(epoch).unwrap();
        // The sentence is pinned whole, local time included.
        assert_eq!(
            pending(now + 1).detail,
            format!("The session will run unattended at {}.", at(now + 1))
        );
        assert_eq!(
            pending(now).detail,
            format!("The session will run unattended at {} (due now).", at(now))
        );
        assert_eq!(
            pending(now - 1).detail,
            format!(
                "The session will run unattended at {} (due now).",
                at(now - 1)
            )
        );
        assert_eq!(pending(now).state, "pending");
    }

    #[test]
    fn local_times_in_sentences_are_the_hosts_wall_clock() {
        let service_running = UnitFacts {
            exists: true,
            active_state: "active".into(),
            exec_main_start_epoch: Some(1_791_499_000),
            ..Default::default()
        };
        let timer = UnitFacts::default();
        let s = schedule_state(&timer, &service_running, Ok(&[]), 1_791_500_000);
        assert_eq!(
            s.detail,
            format!(
                "The scheduled session is running since {}.",
                crate::caldate::local_datetime(1_791_499_000).unwrap()
            )
        );
        let fired = UnitFacts {
            exists: true,
            active_state: "active".into(),
            last_trigger_epoch: Some(1_791_490_000),
            ..Default::default()
        };
        let idle = UnitFacts {
            exists: true,
            active_state: "inactive".into(),
            ..Default::default()
        };
        let s = schedule_state(&fired, &idle, Ok(&[]), 1_791_500_000);
        assert!(
            s.detail.contains(&format!(
                "(fired at {};",
                crate::caldate::local_datetime(1_791_490_000).unwrap()
            )),
            "{}",
            s.detail
        );
        // No local time to give: the epoch itself.
        assert_eq!(local_words(i64::MAX), format!("epoch {}", i64::MAX));
    }

    #[test]
    fn a_timer_that_never_fired_says_why_by_its_own_state() {
        let idle = UnitFacts {
            exists: true,
            active_state: "inactive".into(),
            ..Default::default()
        };
        let with = |state: &str| {
            let timer = UnitFacts {
                exists: true,
                active_state: state.into(),
                on_calendar: Some("2026-10-08 03:00:00".into()),
                ..Default::default()
            };
            let s = schedule_state(&timer, &idle, Ok(&[]), 1_791_500_000);
            assert_eq!(s.state, "missed");
            s.detail
        };
        assert_eq!(
            with("active"),
            "The time 2026-10-08 03:00:00 passed and no session of it is recorded: missed (the host was off, or asleep), or fired before a restart (the trigger time is not kept across a restart of the host); it will not run until it is scheduled again."
        );
        assert_eq!(
            with("inactive"),
            "The timer for 2026-10-08 03:00:00 is inactive and never fired; it will not run until it is scheduled again."
        );
        assert_eq!(
            with(""),
            "The timer for 2026-10-08 03:00:00 is in a state systemctl did not name and never fired; it will not run until it is scheduled again."
        );
    }

    #[test]
    fn a_label_that_cannot_name_a_unit_is_refused_on_either_count_alone() {
        let mut cfg = two_mirrors_and_a_primary();
        // Both are configured mirrors, so the request itself is valid; only
        // the unit-name rule can refuse them.
        cfg.targets.push(mirror_target("both", Some(UUID_A)));
        cfg.targets.push(mirror_target("has space", Some(UUID_A)));
        let state = state_v(4, &[]);
        let now = 1_791_500_000;
        for label in ["both", "has space"] {
            let err = validate_schedule(
                &cfg,
                &state,
                &[label.to_string()],
                now + 600,
                None,
                now,
                &[],
            )
            .unwrap_err();
            assert!(
                err.contains("cannot name a schedule unit"),
                "{label}: {err}"
            );
        }
    }

    #[test]
    fn a_firing_without_its_own_exec_readings_takes_the_earliest_line_after_the_trigger() {
        // Exec readings older than the trigger bound nothing; the window is
        // open-ended, and the line of THIS firing is the earliest after it,
        // not a later Now session's (bd 6obo 2).
        let trigger = 1_791_000_000;
        let lines = [
            json!({"start":trigger+5,"outcome":"refused","exit":1,"unattended":true}),
            json!({"start":trigger+9000,"outcome":"clean","exit":0,"unattended":false}),
        ];
        let refs: Vec<&Value> = lines.iter().collect();
        let found = line_in(&refs, trigger, None, false).unwrap();
        assert_eq!(found["outcome"], "refused");
        // Bounded: the earliest inside the window is still the right one.
        let found = line_in(&refs, trigger, Some(trigger + 10_000), false).unwrap();
        assert_eq!(found["outcome"], "refused");
        // Nothing at or after `from`: none.
        assert!(line_in(&refs, trigger + 20_000, None, false).is_none());
    }

    #[test]
    fn a_bounded_window_reports_the_worst_line_an_open_one_the_earliest() {
        let t = 1_791_000_000;
        let lines = [
            json!({"start":t+5,"outcome":"clean","exit":0,"unattended":true}),
            json!({"start":t+905,"outcome":"stopped","exit":7,"unattended":true}),
            json!({"start":t+9000,"outcome":"clean","exit":0,"unattended":false}),
        ];
        let refs: Vec<&Value> = lines.iter().collect();
        // Bounded: the run's window holds both drives' lines; the failure wins.
        assert_eq!(
            line_in(&refs, t, Some(t + 2000), false).unwrap()["outcome"],
            "stopped"
        );
        // Bounded, all clean: the earliest.
        let clean = [
            json!({"start":t+5,"outcome":"clean","exit":0}),
            json!({"start":t+905,"outcome":"clean","exit":0}),
        ];
        let crefs: Vec<&Value> = clean.iter().collect();
        assert_eq!(
            line_in(&crefs, t, Some(t + 2000), false).unwrap()["start"],
            t + 5
        );
        // Open-ended: the earliest after the trigger, never a later session's failure.
        let later_fail = [
            json!({"start":t+5,"outcome":"clean","exit":0}),
            json!({"start":t+9000,"outcome":"stopped","exit":7}),
        ];
        let lrefs: Vec<&Value> = later_fail.iter().collect();
        assert_eq!(line_in(&lrefs, t, None, false).unwrap()["outcome"], "clean");
        // A line with no exit recorded counts as not clean.
        let no_exit = [
            json!({"start":t+5,"outcome":"clean","exit":0}),
            json!({"start":t+905,"outcome":"kept"}),
        ];
        let nrefs: Vec<&Value> = no_exit.iter().collect();
        assert_eq!(
            line_in(&nrefs, t, Some(t + 2000), false).unwrap()["outcome"],
            "kept"
        );
    }
}
