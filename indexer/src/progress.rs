/// Log level for progress messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogLevel {
    Debug,
    Info,
    Warning,
    Error,
}

impl LogLevel {
    /// The level word the GUI's job log reads (`JobLog`'s `level`).
    pub fn word(self) -> &'static str {
        match self {
            LogLevel::Debug => "debug",
            LogLevel::Info => "info",
            LogLevel::Warning => "warn",
            LogLevel::Error => "error",
        }
    }
}

/// Callback trait for reporting progress from long-running operations.
/// Implementations must be Send + Sync for use across threads.
pub trait ProgressCallback: Send + Sync {
    /// A new stage has started (e.g., "Snapshotting", "Sending").
    fn on_stage(&self, stage: &str, total_steps: u64);

    /// Progress within the current stage.
    fn on_progress(&self, current: u64, total: u64, message: &str);

    /// Throughput update (bytes per second).
    fn on_throughput(&self, bytes_per_sec: u64);

    /// Log message at the given level.
    fn on_log(&self, level: LogLevel, message: &str);

    /// Processes a mount clearing stopped, each as `SIGTERM to pid 300
    /// (command; user u, unit s)`, for a job that reports them (bd
    /// DAS-Backup-Manager-su1b.32). Already said by [`Self::on_log`].
    fn on_stopped(&self, _sent: &[String]) {}

    /// Operation completed.
    fn on_complete(&self, success: bool, summary: &str);

    /// The job's cancellation token, if it can be cancelled at all: the GUI's
    /// jobs (the D-Bus helper) have one, the CLI's do not — `None` is never
    /// cancelled, and waits the way it always did.
    fn cancel_token(&self) -> Option<&CancelToken> {
        None
    }
}

/// A cancel asked for, and whether the work acted on it.
///
/// Cancel means *stop at the next safe boundary*: a stage in progress — a
/// btrbk send or receive, a btrfs subvolume operation, a config or database
/// write, an unmount — is never interrupted; the job stops before it begins
/// the next stage, and still unmounts what it mounted, lets go of its locks
/// and records what it did. A lock wait is a boundary at every look.
#[derive(Debug, Default)]
pub struct CancelToken {
    requested: std::sync::atomic::AtomicBool,
    honoured: std::sync::atomic::AtomicBool,
}

impl CancelToken {
    /// The client asked for the job to stop.
    pub fn cancel(&self) {
        self.requested
            .store(true, std::sync::atomic::Ordering::Release);
    }

    pub fn is_requested(&self) -> bool {
        self.requested.load(std::sync::atomic::Ordering::Acquire)
    }

    /// A boundary: `true` — stop here, and the job is now one that a cancel
    /// cut short — when a cancel was asked for.
    pub fn stop_here(&self) -> bool {
        let stop = self.is_requested();
        if stop {
            self.honoured
                .store(true, std::sync::atomic::Ordering::Release);
        }
        stop
    }

    /// Whether the work stopped early because of the cancel. `false` with
    /// [`is_requested`](Self::is_requested) means the cancel came too late
    /// to stop anything.
    pub fn honoured(&self) -> bool {
        self.honoured.load(std::sync::atomic::Ordering::Acquire)
    }
}

/// A boundary in a job reporting to `progress`: whether to stop here. Never
/// for a job with no [`CancelToken`].
pub fn stop_requested(progress: &dyn ProgressCallback) -> bool {
    progress.cancel_token().is_some_and(CancelToken::stop_here)
}

/// Whether a cancel was asked for the job reporting to `progress`, without
/// acting on it: unlike [`stop_requested`], the job is not yet one a cancel
/// cut short. For work that must first see whether the cancel stopped it.
pub fn cancel_requested(progress: &dyn ProgressCallback) -> bool {
    progress
        .cancel_token()
        .is_some_and(CancelToken::is_requested)
}

/// Whether a cancel stopped the job reporting to `progress` before its end.
pub fn cut_short(progress: &dyn ProgressCallback) -> bool {
    progress.cancel_token().is_some_and(CancelToken::honoured)
}

/// No-op implementation for when progress reporting isn't needed.
pub struct NullProgress;

impl ProgressCallback for NullProgress {
    fn on_stage(&self, _: &str, _: u64) {}
    fn on_progress(&self, _: u64, _: u64, _: &str) {}
    fn on_throughput(&self, _: u64) {}
    fn on_log(&self, _: LogLevel, _: &str) {}
    fn on_complete(&self, _: bool, _: &str) {}
}

/// The stage a job's `JobProgress` signals name. A progress event carries no
/// stage of its own, so it names the last stage the job entered: a stage the
/// GUI acts on (an attended session's `<label>:wait`, bd
/// DAS-Backup-Manager-343p) stays on screen until the next stage, instead of
/// being replaced by the next percentage. Before any stage: `"progress"`.
#[derive(Debug, Default)]
pub struct SignalStage(Option<String>);

impl SignalStage {
    /// The stage to name for `event`'s signal; a stage event becomes the
    /// stage later progress events name.
    pub fn name_for(&mut self, event: &ProgressEvent) -> String {
        if let ProgressEvent::Stage { stage, .. } = event {
            self.0 = Some(stage.clone());
        }
        self.0.clone().unwrap_or_else(|| "progress".to_owned())
    }
}

/// One progress event, in the form a [`ProgressSink`] receives it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProgressEvent {
    Stage {
        stage: String,
        total_steps: u64,
    },
    Progress {
        current: u64,
        total: u64,
        message: String,
    },
    Log {
        level: LogLevel,
        message: String,
    },
    /// The job is over. [`OrderedProgress`] delivers exactly one, last.
    Finished {
        success: bool,
        summary: String,
    },
}

impl ProgressEvent {
    /// The percentage a stage starts at: 0 when it has steps to count, and
    /// [`Self::UNCOUNTED`] when it is one step (a single btrbk call, one
    /// snapshot restored) and nothing will be counted until it ends.
    pub fn stage_percent(total_steps: u64) -> i32 {
        if total_steps > 1 { 0 } else { Self::UNCOUNTED }
    }

    /// A stage's progress that cannot be measured: shown as busy, not as 0%.
    pub const UNCOUNTED: i32 = -1;

    /// `current` as a whole percentage of `total`, capped at 100; 0 when
    /// `total` is 0 (nothing to measure against).
    pub fn percent(current: u64, total: u64) -> i32 {
        (u128::from(current) * 100)
            .checked_div(u128::from(total))
            .map_or(0, |p| p.min(100) as i32)
    }
}

/// Where an [`OrderedProgress`] delivers its events — for the D-Bus helper,
/// the signal emitter. Called from one thread only, one event at a time.
pub trait ProgressSink: Send + 'static {
    /// Every log line of the job, in order, cancelled or not: the record an
    /// operator reads afterwards (the helper's journal). Called before
    /// `emit` for the same line.
    fn journal(&mut self, level: LogLevel, message: &str);
    /// Delivered to the job's client. After `cancel`, only `Finished`.
    fn emit(&mut self, event: ProgressEvent);
}

/// A [`ProgressCallback`] that delivers every event to a sink in the order
/// the job produced it, and ends with exactly one [`ProgressEvent::Finished`].
///
/// The D-Bus helper used to spawn one task per event to emit its signal, so
/// lines a job wrote together could overtake each other on the way to the
/// GUI, and a job's finished signal could arrive before its last log lines
/// — or twice, once from the library's `on_complete` and once from the
/// helper (bd DAS-Backup-Manager-6bp). Here every event goes into one queue
/// and one thread drains it, so the order out is the order in.
///
/// `on_complete` does not end the job: the library calls it from inside a
/// step whose caller may still unmount, record and report. Its summary is
/// delivered as a log line, and only [`OrderedProgress::finish`] sends
/// `Finished`.
///
/// Cancellation (`cancel`) is a rule of this queue too: once a job is
/// cancelled its client has stopped listening for progress, so stage and
/// progress events are dropped and log lines are no longer sent to it — but
/// every log line still reaches `ProgressSink::journal`, because the work
/// goes on as root after a cancel and its record must not go silent, and the
/// end is never dropped.
/// `finish` still sends exactly one `Finished` when the work really stops:
/// failed and saying `cancelled — …` when a boundary acted on the cancel
/// ([`CancelToken::honoured`]); otherwise the work's real outcome, saying the
/// cancel came too late to stop anything (bd DAS-Backup-Manager-yq2).
pub struct OrderedProgress {
    /// Each event, and whether it still goes to the client.
    tx: std::sync::Mutex<Option<std::sync::mpsc::Sender<(ProgressEvent, bool)>>>,
    drain: std::sync::Mutex<Option<std::thread::JoinHandle<()>>>,
    cancel: CancelToken,
}

impl OrderedProgress {
    pub fn new(mut sink: impl ProgressSink) -> Self {
        let (tx, rx) = std::sync::mpsc::channel::<(ProgressEvent, bool)>();
        let drain = std::thread::spawn(move || {
            for (event, to_client) in rx {
                if let ProgressEvent::Log { level, message } = &event {
                    sink.journal(*level, message);
                }
                if to_client {
                    sink.emit(event);
                }
            }
        });
        Self {
            tx: std::sync::Mutex::new(Some(tx)),
            drain: std::sync::Mutex::new(Some(drain)),
            cancel: CancelToken::default(),
        }
    }

    /// The job's client cancelled it: stop sending it progress (log lines
    /// still reach the journal), and end it as cancelled when `finish` is
    /// called.
    pub fn cancel(&self) {
        self.cancel.cancel();
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancel.is_requested()
    }

    fn send(&self, event: ProgressEvent) {
        let to_client = !self.is_cancelled();
        // A cancelled job's log lines still go to the journal; its stage
        // and progress events go nowhere.
        if !to_client && !matches!(event, ProgressEvent::Log { .. }) {
            return;
        }
        let guard = self.tx.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(tx) = guard.as_ref() {
            // Fails only when the drain thread is gone, i.e. the sink
            // panicked; there is nobody left to deliver to.
            let _ = tx.send((event, to_client));
        }
    }

    /// End the job: queue `Finished` behind everything already sent, then
    /// wait until the sink has received it. Later calls, and events sent
    /// after this, are dropped — the job has exactly one end.
    pub fn finish(&self, success: bool, summary: &str) {
        let tx = self.tx.lock().unwrap_or_else(|e| e.into_inner()).take();
        let Some(tx) = tx else { return };
        let event = if self.cancel.honoured() {
            ProgressEvent::Finished {
                success: false,
                summary: if summary.starts_with("cancelled") {
                    summary.to_owned()
                } else {
                    format!("cancelled — {summary}")
                },
            }
        } else if self.is_cancelled() {
            // Asked for, but no boundary was left to act on it: the work ran
            // to its end, and the end is what it was.
            ProgressEvent::Finished {
                success,
                summary: format!(
                    "{summary}\n(cancel requested too late to stop anything: \
                     the work had already finished)"
                ),
            }
        } else {
            ProgressEvent::Finished {
                success,
                summary: summary.to_owned(),
            }
        };
        let _ = tx.send((event, true));
        drop(tx);
        let drain = self.drain.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(drain) = drain
            && drain.join().is_err()
        {
            eprintln!("progress: the event sink panicked; some job events were not delivered");
        }
    }
}

impl ProgressCallback for OrderedProgress {
    fn on_stage(&self, stage: &str, total_steps: u64) {
        self.send(ProgressEvent::Stage {
            stage: stage.to_owned(),
            total_steps,
        });
    }

    fn on_progress(&self, current: u64, total: u64, message: &str) {
        self.send(ProgressEvent::Progress {
            current,
            total,
            message: message.to_owned(),
        });
    }

    fn on_throughput(&self, _bytes_per_sec: u64) {
        // No sink shows throughput on its own; it reaches the GUI inside
        // progress messages.
    }

    fn on_log(&self, level: LogLevel, message: &str) {
        self.send(ProgressEvent::Log {
            level,
            message: message.to_owned(),
        });
    }

    fn cancel_token(&self) -> Option<&CancelToken> {
        Some(&self.cancel)
    }

    fn on_complete(&self, success: bool, summary: &str) {
        self.send(ProgressEvent::Log {
            level: if success {
                LogLevel::Info
            } else {
                LogLevel::Error
            },
            message: summary.to_owned(),
        });
    }
}

impl Drop for OrderedProgress {
    /// A job dropped without `finish` (it panicked) still delivers what it
    /// queued; no `Finished` is invented for it.
    fn drop(&mut self) {
        self.tx.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(drain) = self.drain.lock().unwrap_or_else(|e| e.into_inner()).take()
            && drain.join().is_err()
        {
            eprintln!("progress: the event sink panicked; some job events were not delivered");
        }
    }
}

/// Collects progress events into vectors for testing.
#[cfg(test)]
pub struct TestProgress {
    pub stages: std::sync::Mutex<Vec<(String, u64)>>,
    /// Every `on_progress`, as `(current, total, message)`.
    pub steps: std::sync::Mutex<Vec<(u64, u64, String)>>,
    /// Every `on_throughput`, in bytes per second.
    pub throughput: std::sync::Mutex<Vec<u64>>,
    pub logs: std::sync::Mutex<Vec<(LogLevel, String)>>,
    pub completed: std::sync::Mutex<Option<(bool, String)>>,
    /// `Some` for a job that can be cancelled ([`TestProgress::cancellable`]).
    pub cancel: Option<CancelToken>,
}

#[cfg(test)]
impl Default for TestProgress {
    fn default() -> Self {
        Self {
            stages: std::sync::Mutex::new(Vec::new()),
            steps: std::sync::Mutex::new(Vec::new()),
            throughput: std::sync::Mutex::new(Vec::new()),
            logs: std::sync::Mutex::new(Vec::new()),
            completed: std::sync::Mutex::new(None),
            cancel: None,
        }
    }
}

#[cfg(test)]
impl TestProgress {
    pub fn new() -> Self {
        Self::default()
    }

    /// A job the GUI could cancel: it carries a [`CancelToken`].
    pub fn cancellable() -> Self {
        Self {
            cancel: Some(CancelToken::default()),
            ..Self::default()
        }
    }
}

#[cfg(test)]
impl ProgressCallback for TestProgress {
    fn on_stage(&self, stage: &str, total_steps: u64) {
        self.stages
            .lock()
            .unwrap()
            .push((stage.to_string(), total_steps));
    }

    fn on_progress(&self, current: u64, total: u64, message: &str) {
        self.steps
            .lock()
            .unwrap()
            .push((current, total, message.to_string()));
    }

    fn on_throughput(&self, bytes_per_sec: u64) {
        self.throughput.lock().unwrap().push(bytes_per_sec);
    }

    fn on_log(&self, level: LogLevel, message: &str) {
        self.logs.lock().unwrap().push((level, message.to_string()));
    }

    fn on_complete(&self, success: bool, summary: &str) {
        *self.completed.lock().unwrap() = Some((success, summary.to_string()));
    }

    fn cancel_token(&self) -> Option<&CancelToken> {
        self.cancel.as_ref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn null_progress_is_send_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<NullProgress>();
    }

    #[test]
    fn test_progress_collects_events() {
        let tp = TestProgress::new();
        tp.on_stage("Snapshotting", 5);
        tp.on_log(LogLevel::Info, "Starting snapshot");
        tp.on_complete(true, "Done");

        let stages = tp.stages.lock().unwrap();
        assert_eq!(stages.len(), 1);
        assert_eq!(stages[0].0, "Snapshotting");
        assert_eq!(stages[0].1, 5);

        let logs = tp.logs.lock().unwrap();
        assert_eq!(logs.len(), 1);
        assert_eq!(logs[0].0, LogLevel::Info);

        let completed = tp.completed.lock().unwrap();
        assert!(completed.as_ref().unwrap().0);
    }

    /// Records what a sink received. `delay` slows each `emit` by a time that
    /// SHRINKS with every event: with one task per event, a later event
    /// overtakes an earlier one, so the order out would no longer be the
    /// order in.
    struct Collect {
        got: std::sync::Arc<std::sync::Mutex<Vec<ProgressEvent>>>,
        journal: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        delay: Option<u64>,
    }

    impl ProgressSink for Collect {
        fn journal(&mut self, level: LogLevel, message: &str) {
            self.journal
                .lock()
                .unwrap()
                .push(format!("[{}] {message}", level.word()));
        }

        fn emit(&mut self, event: ProgressEvent) {
            if let Some(ms) = self.delay.as_mut() {
                std::thread::sleep(std::time::Duration::from_millis(*ms));
                *ms = ms.saturating_sub(1);
            }
            self.got.lock().unwrap().push(event);
        }
    }

    fn collecting(
        delay: Option<u64>,
    ) -> (
        OrderedProgress,
        std::sync::Arc<std::sync::Mutex<Vec<ProgressEvent>>>,
    ) {
        let got = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let progress = OrderedProgress::new(Collect {
            got: got.clone(),
            journal: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
            delay,
        });
        (progress, got)
    }

    fn log(n: usize) -> ProgressEvent {
        ProgressEvent::Log {
            level: LogLevel::Info,
            message: format!("line {n}"),
        }
    }

    #[test]
    fn ordered_progress_delivers_events_in_the_order_they_were_made() {
        let (progress, got) = collecting(Some(20));
        for n in 0..20 {
            progress.on_log(LogLevel::Info, &format!("line {n}"));
        }
        progress.finish(true, "done");
        let got = got.lock().unwrap().clone();
        let mut want: Vec<ProgressEvent> = (0..20).map(log).collect();
        want.push(ProgressEvent::Finished {
            success: true,
            summary: "done".into(),
        });
        assert_eq!(got, want);
    }

    #[test]
    fn ordered_progress_keeps_every_kind_of_event_in_one_order() {
        let (progress, got) = collecting(Some(6));
        progress.on_stage("Mounting", 2);
        progress.on_progress(1, 2, "half");
        progress.on_log(LogLevel::Warning, "careful");
        progress.on_throughput(1234);
        progress.on_complete(false, "it went wrong");
        progress.finish(false, "Backup failed");
        assert_eq!(
            *got.lock().unwrap(),
            vec![
                ProgressEvent::Stage {
                    stage: "Mounting".into(),
                    total_steps: 2
                },
                ProgressEvent::Progress {
                    current: 1,
                    total: 2,
                    message: "half".into()
                },
                ProgressEvent::Log {
                    level: LogLevel::Warning,
                    message: "careful".into()
                },
                // on_complete is a log line, never a second end.
                ProgressEvent::Log {
                    level: LogLevel::Error,
                    message: "it went wrong".into()
                },
                ProgressEvent::Finished {
                    success: false,
                    summary: "Backup failed".into()
                },
            ]
        );
    }

    #[test]
    fn a_successful_on_complete_is_an_info_line() {
        let (progress, got) = collecting(None);
        progress.on_complete(true, "all good");
        progress.finish(true, "end");
        assert_eq!(
            got.lock().unwrap()[0],
            ProgressEvent::Log {
                level: LogLevel::Info,
                message: "all good".into()
            }
        );
    }

    #[test]
    fn finished_is_sent_exactly_once_and_last() {
        let (progress, got) = collecting(None);
        progress.on_log(LogLevel::Info, "before");
        progress.finish(true, "first");
        progress.finish(false, "second");
        progress.on_log(LogLevel::Info, "after");
        let got = got.lock().unwrap().clone();
        assert_eq!(
            got,
            vec![
                log_msg("before"),
                ProgressEvent::Finished {
                    success: true,
                    summary: "first".into()
                }
            ]
        );
    }

    fn log_msg(m: &str) -> ProgressEvent {
        ProgressEvent::Log {
            level: LogLevel::Info,
            message: m.into(),
        }
    }

    #[test]
    fn finish_waits_until_the_sink_has_everything() {
        // A slow sink: finish must not return while events are still queued.
        let (progress, got) = collecting(Some(30));
        progress.on_log(LogLevel::Info, "slow");
        progress.finish(true, "end");
        assert_eq!(got.lock().unwrap().len(), 2);
    }

    #[test]
    fn a_job_dropped_without_finish_delivers_its_events_and_no_finished() {
        let (progress, got) = collecting(Some(10));
        progress.on_log(LogLevel::Info, "partial");
        drop(progress);
        assert_eq!(*got.lock().unwrap(), vec![log_msg("partial")]);
    }

    #[test]
    fn a_one_step_stage_starts_uncounted_and_a_counted_one_at_zero() {
        // -1 on the wire: the GUI shows any negative percentage as busy.
        assert_eq!(ProgressEvent::stage_percent(1), -1);
        assert_eq!(ProgressEvent::stage_percent(0), -1);
        assert_eq!(ProgressEvent::stage_percent(2), 0);
        assert_eq!(ProgressEvent::stage_percent(469), 0);
    }

    /// An attended session's wait stage, then its percentage: the signal for
    /// the percentage still names the wait stage (bd DAS-Backup-Manager-343p,
    /// seen live 2026-11-21: the GUI read "progress" and lost the operator's
    /// instruction).
    #[test]
    fn a_progress_signal_names_the_stage_the_job_is_in() {
        let progress = |current| ProgressEvent::Progress {
            current,
            total: 100,
            message: "x".into(),
        };
        let stage = |s: &str| ProgressEvent::Stage {
            stage: s.into(),
            total_steps: 9,
        };
        let mut names = SignalStage::default();
        assert_eq!(names.name_for(&progress(1)), "progress");
        assert_eq!(names.name_for(&stage("B:wait")), "B:wait");
        assert_eq!(names.name_for(&progress(11)), "B:wait");
        let log = ProgressEvent::Log {
            level: LogLevel::Info,
            message: "y".into(),
        };
        assert_eq!(names.name_for(&log), "B:wait");
        assert_eq!(names.name_for(&stage("B:shutdown")), "B:shutdown");
        assert_eq!(names.name_for(&progress(95)), "B:shutdown");
    }

    #[test]
    fn percent_is_capped_and_zero_without_a_total() {
        assert_eq!(ProgressEvent::percent(1, 4), 25);
        assert_eq!(ProgressEvent::percent(4, 4), 100);
        assert_eq!(ProgressEvent::percent(9, 4), 100);
        assert_eq!(ProgressEvent::percent(3, 0), 0);
        assert_eq!(ProgressEvent::percent(0, 7), 0);
        assert_eq!(ProgressEvent::percent(u64::MAX, u64::MAX), 100);
    }

    #[test]
    fn level_words_are_what_the_gui_colours_by() {
        // gui/src/progresspanel.cpp matches "warn"/"warning" and "error".
        assert_eq!(LogLevel::Debug.word(), "debug");
        assert_eq!(LogLevel::Info.word(), "info");
        assert_eq!(LogLevel::Warning.word(), "warn");
        assert_eq!(LogLevel::Error.word(), "error");
    }

    #[test]
    fn a_cancel_too_late_to_stop_anything_ends_with_the_real_outcome() {
        let (progress, got) = collecting(None);
        progress.on_log(LogLevel::Info, "before");
        assert!(!progress.is_cancelled());
        progress.cancel();
        assert!(progress.is_cancelled());
        progress.on_log(LogLevel::Info, "after");
        progress.on_stage("Sending", 1);
        progress.on_progress(1, 1, "sent");
        progress.on_complete(true, "Backup succeeded");
        // No boundary acted on the cancel: the work ran to its end, so the
        // end is its own — success, as `backup_runs` records it (bd yq2) —
        // and it says the cancel came too late.
        progress.finish(true, "Backup succeeded");
        progress.finish(true, "again");
        assert_eq!(
            *got.lock().unwrap(),
            vec![
                log_msg("before"),
                ProgressEvent::Finished {
                    success: true,
                    summary: "Backup succeeded\n(cancel requested too late to stop \
                              anything: the work had already finished)"
                        .into()
                },
            ]
        );
    }

    #[test]
    fn a_job_a_cancel_cut_short_ends_failed_and_says_cancelled() {
        let (progress, got) = collecting(None);
        progress.cancel();
        assert!(!cut_short(&progress), "asked for is not acted on");
        assert!(stop_requested(&progress));
        assert!(cut_short(&progress));
        progress.finish(true, "stopped after mounting the sources");
        progress.finish(true, "again");
        assert_eq!(
            *got.lock().unwrap(),
            vec![ProgressEvent::Finished {
                success: false,
                summary: "cancelled — stopped after mounting the sources".into()
            }]
        );
        // A summary that already says so is not said twice.
        let (progress, got) = collecting(None);
        progress.cancel();
        assert!(stop_requested(&progress));
        progress.finish(false, "cancelled after the snapshot step");
        assert_eq!(
            *got.lock().unwrap(),
            vec![ProgressEvent::Finished {
                success: false,
                summary: "cancelled after the snapshot step".into()
            }]
        );
    }

    #[test]
    fn a_job_with_no_token_is_never_stopped() {
        // No token at all — not a token that is never cancelled: a job with
        // one waits for a lock by looking again, one without blocks.
        assert!(NullProgress.cancel_token().is_none());
        assert!(TestProgress::new().cancel_token().is_none());
        assert!(!stop_requested(&NullProgress));
        assert!(!cut_short(&NullProgress));
        let token = CancelToken::default();
        assert!(!token.stop_here() && !token.honoured());
    }

    #[test]
    fn a_job_not_cancelled_ends_with_its_own_result() {
        let (progress, got) = collecting(None);
        progress.finish(false, "Mount failed");
        assert_eq!(
            *got.lock().unwrap(),
            vec![ProgressEvent::Finished {
                success: false,
                summary: "Mount failed".into()
            }]
        );
    }

    type Shared<T> = std::sync::Arc<std::sync::Mutex<Vec<T>>>;

    fn journalled() -> (OrderedProgress, Shared<ProgressEvent>, Shared<String>) {
        let got = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let journal = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let progress = OrderedProgress::new(Collect {
            got: got.clone(),
            journal: journal.clone(),
            delay: None,
        });
        (progress, got, journal)
    }

    #[test]
    fn every_log_line_reaches_the_journal_and_the_client_when_not_cancelled() {
        let (progress, got, journal) = journalled();
        progress.on_log(LogLevel::Warning, "one");
        progress.on_stage("Sending", 1);
        progress.on_log(LogLevel::Info, "two");
        progress.finish(true, "done");
        assert_eq!(*journal.lock().unwrap(), vec!["[warn] one", "[info] two"]);
        let got = got.lock().unwrap().clone();
        assert_eq!(got.len(), 4, "{got:?}");
    }

    /// After a cancel the work goes on as root: its log lines must still
    /// reach the journal, though the client hears only the end.
    #[test]
    fn a_cancelled_job_keeps_writing_to_the_journal_but_not_to_the_client() {
        let (progress, got, journal) = journalled();
        progress.on_log(LogLevel::Info, "before");
        progress.cancel();
        progress.on_log(LogLevel::Error, "after the cancel");
        progress.on_stage("Sending", 1);
        progress.on_complete(true, "Backup succeeded");
        progress.finish(true, "Backup succeeded");
        assert_eq!(
            *journal.lock().unwrap(),
            vec![
                "[info] before",
                "[error] after the cancel",
                "[info] Backup succeeded"
            ]
        );
        let got = got.lock().unwrap();
        assert_eq!(got.len(), 2, "{got:?}");
        assert_eq!(got[0], log_msg("before"));
        assert!(matches!(
            got[1],
            ProgressEvent::Finished { success: true, .. }
        ));
    }
}
