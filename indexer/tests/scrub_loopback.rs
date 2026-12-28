//! End-to-end scrub-engine tests against a real BTRFS filesystem on a loop
//! device. These are `#[ignore]`d and root-gated: they create loop devices,
//! device-mapper targets, and real mounts, and they run genuine
//! `btrfs scrub` passes.
//!
//! Run with:
//!
//! ```text
//! sudo -E cargo test --target-dir ../build/cargo-target \
//!     --test scrub_loopback -- --ignored --nocapture --test-threads=1
//! ```
//!
//! `--test-threads=1` matters: both tests take the real
//! `/run/das-scrub.lock` and `/run/das-maintenance.lock`, and both manipulate
//! process-wide environment variables.

use std::path::{Path, PathBuf};
use std::process::Command;

use buttered_dasd::config::{Config, Retention, Target, TargetRole};
use buttered_dasd::progress::{LogLevel, ProgressCallback};
use buttered_dasd::scrub::{
    self, LiveScrubState, PassStatus, ScrubOutcome, ScrubStartMode, live_scrub_state,
};

// ---------------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------------

fn now_secs() -> i64 {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap();
    i64::try_from(now.as_secs()).unwrap()
}

fn is_root() -> bool {
    // SAFETY: geteuid() is always safe.
    unsafe { libc::geteuid() == 0 }
}

fn run(cmd: &str, args: &[&str]) -> (bool, String) {
    let out = Command::new(cmd)
        .args(args)
        .output()
        .unwrap_or_else(|e| panic!("cannot execute {cmd}: {e}"));
    let mut text = String::from_utf8_lossy(&out.stdout).to_string();
    text.push_str(&String::from_utf8_lossy(&out.stderr));
    (out.status.success(), text)
}

fn must(cmd: &str, args: &[&str]) -> String {
    let (ok, text) = run(cmd, args);
    assert!(ok, "{cmd} {args:?} failed: {text}");
    text
}

/// Loop-backed BTRFS filesystem that tears itself down on drop — including on
/// panic, so a failed assertion never leaves a loop device or a stray record
/// in `/var/lib/btrfs` behind.
struct Rig {
    dir: PathBuf,
    image: PathBuf,
    loop_dev: String,
    uuid: String,
    mount_point: PathBuf,
    dm_name: Option<String>,
}

impl Rig {
    fn new(tag: &str) -> Self {
        Self::new_sized(tag, 1)
    }

    /// Like [`Rig::new`] but with a caller-chosen image size in GiB, for tests
    /// that need more data than the 1 GiB default so a slowed scrub can be
    /// cancelled mid-pass and leave a genuine resumable position.
    fn new_sized(tag: &str, image_gib: u32) -> Self {
        let dir = PathBuf::from(format!(
            "/var/tmp/das-scrub-it-{tag}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create rig dir");
        let image = dir.join("disk.img");
        let mount_point = dir.join("mnt");
        std::fs::create_dir_all(&mount_point).expect("create mount dir");

        must(
            "truncate",
            &["-s", &format!("{image_gib}G"), image.to_str().unwrap()],
        );
        let loop_dev = must("losetup", &["--find", "--show", image.to_str().unwrap()])
            .trim()
            .to_string();
        must("mkfs.btrfs", &["-q", "-L", "das-scrub-it", &loop_dev]);
        let uuid = must("blkid", &["-s", "UUID", "-o", "value", &loop_dev])
            .trim()
            .to_string();
        assert!(!uuid.is_empty(), "mkfs produced no UUID");

        let rig = Rig {
            dir,
            image,
            loop_dev,
            uuid,
            mount_point,
            dm_name: None,
        };
        // Seed with real data so the scrub has something to verify.
        rig.with_temporary_mount(|mnt| {
            must(
                "dd",
                &[
                    "if=/dev/zero",
                    &format!("of={}/data.bin", mnt.display()),
                    "bs=1M",
                    "count=300",
                    "status=none",
                ],
            );
            must("sync", &[]);
        });
        rig
    }

    /// Mount, run `f`, unmount — used for setup only; the engine does its own
    /// mounting.
    fn with_temporary_mount(&self, f: impl FnOnce(&Path)) {
        must(
            "mount",
            &[
                "-t",
                "btrfs",
                &format!("UUID={}", self.uuid),
                self.mount_point.to_str().unwrap(),
            ],
        );
        f(&self.mount_point);
        must("umount", &[self.mount_point.to_str().unwrap()]);
    }

    /// True when some other process still has the mount in use: an open file
    /// under it, or its working directory or root there. `btrfs scrub start`
    /// forks a daemon that holds the mount until it has written the status
    /// record and exited, and `btrfs scrub cancel` returns as soon as the
    /// kernel stops the scrub, which can be before that. A starved daemon is
    /// the CI flake `umount: target is busy` (bd DAS-Backup-Manager-uk3v.4).
    fn mount_in_use(&self) -> bool {
        let me = std::process::id().to_string();
        let Ok(procs) = std::fs::read_dir("/proc") else {
            return true; // cannot look: assume busy, never a false "idle"
        };
        for entry in procs.flatten() {
            let name = entry.file_name();
            let Some(pid) = name
                .to_str()
                .filter(|n| n.bytes().all(|b| b.is_ascii_digit()))
            else {
                continue;
            };
            if pid == me {
                continue;
            }
            let base = entry.path();
            let mut links = vec![base.join("cwd"), base.join("root")];
            if let Ok(fds) = std::fs::read_dir(base.join("fd")) {
                links.extend(fds.flatten().map(|f| f.path()));
            }
            if links
                .iter()
                .filter_map(|l| std::fs::read_link(l).ok())
                .any(|t| t.starts_with(&self.mount_point))
            {
                return true;
            }
        }
        false
    }

    /// Wait until nothing but this test uses the mount, so `umount` cannot
    /// meet a scrub daemon still on its way out. Returns whether it went idle
    /// within `timeout`.
    fn wait_mount_idle(&self, timeout: std::time::Duration) -> bool {
        let deadline = std::time::Instant::now() + timeout;
        while self.mount_in_use() {
            if std::time::Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        true
    }

    /// Unmount the rig, retrying while the mount is busy. This host also runs
    /// the CI runners and other jobs, and any of them may briefly look into a
    /// new mount (a scanner, a mount-table watcher); `umount` then says "target
    /// is busy" though nothing the test did holds it. Waits for idle first.
    fn umount_when_idle(&self) {
        let mnt = self.mount_point.to_str().unwrap();
        let mut last = String::new();
        for _ in 0..40 {
            let _ = self.wait_mount_idle(std::time::Duration::from_secs(60));
            let (ok, text) = run("umount", &[mnt]);
            if ok {
                return;
            }
            last = text;
            std::thread::sleep(std::time::Duration::from_millis(250));
        }
        panic!("umount {mnt} still failing after 10 s of retries: {last}");
    }

    /// Cancel a running scrub and wait for the scrub daemon to finish with the
    /// mount, which is also when it has written the status record. The cancel
    /// itself may fail (nothing running), so its result is ignored.
    fn cancel_scrub_and_settle(&self) {
        let mnt = self.mount_point.to_str().unwrap();
        let _ = run("btrfs", &["scrub", "cancel", mnt]);
        assert!(
            self.wait_mount_idle(std::time::Duration::from_secs(60)),
            "something still holds {mnt} 60 s after `btrfs scrub cancel`"
        );
    }

    fn status_record(&self) -> PathBuf {
        PathBuf::from(format!("/var/lib/btrfs/scrub.status.{}", self.uuid))
    }

    fn read_record(&self) -> String {
        std::fs::read_to_string(self.status_record()).unwrap_or_default()
    }

    /// Overwrite the saved record with the aborted shape — `canceled:0
    /// finished:0` — mirroring what a scrub killed by a USB drop or a reboot
    /// leaves behind, with a start time far in the past. Error counters are
    /// zero: this fixture represents a *clean* interruption (no errors found
    /// before the abort), so a resume that finds no further errors completes
    /// cleanly. Resume carries prior counters forward — unlike the old
    /// force-start, which reset them — so a nonzero here would surface in the
    /// completed record and is not what this fixture is testing.
    fn forge_aborted_record(&self, t_start: i64) {
        let record = format!(
            "scrub status:1\n{}:1|data_extents_scrubbed:4800|tree_extents_scrubbed:80|\
data_bytes_scrubbed:314572800|tree_bytes_scrubbed:1310720|read_errors:0|csum_errors:0|\
verify_errors:0|no_csum:0|csum_discards:0|super_errors:0|malloc_errors:0|\
uncorrectable_errors:0|corrected_errors:0|last_physical:660602880|t_start:{t_start}|\
t_resumed:0|duration:0|canceled:0|finished:0\n",
            self.uuid
        );
        std::fs::write(self.status_record(), record).expect("forge record");
    }

    /// Rewrite the *current* saved record's terminal flags to the aborted
    /// (crash) signature `canceled:0 finished:0`, keeping the real
    /// `last_physical` and counters intact. A clean `btrfs scrub cancel` writes
    /// `canceled:1 finished:1` (→ `Canceled`), but a reboot or unmount that
    /// kills a scrub mid-write leaves `canceled:0 finished:0` (→ `Aborted`).
    /// This produces that crash signature deterministically on top of a genuine
    /// partial position, which a cancel-then-race cannot do reliably.
    fn mark_record_aborted(&self) {
        let record = self.read_record();
        let aborted = record
            .replace("canceled:1", "canceled:0")
            .replace("finished:1", "finished:0");
        std::fs::write(self.status_record(), aborted).expect("rewrite record aborted");
    }

    /// Write `gib` GiB of incompressible data into the (temporarily mounted)
    /// filesystem, so a delayed scrub has enough to verify that it cannot
    /// finish before being cancelled.
    fn fill_incompressible_gib(&self, gib: u32) {
        self.with_temporary_mount(|mnt| {
            for i in 0..gib {
                must(
                    "dd",
                    &[
                        "if=/dev/urandom",
                        &format!("of={}/blob{i}.bin", mnt.display()),
                        "bs=1M",
                        "count=1024",
                        "status=none",
                    ],
                );
            }
            must("sync", &[]);
        });
    }

    /// `data_bytes_scrubbed` from the saved status record, summed is unnecessary
    /// on this single-device rig. Returns 0 if the field is absent.
    fn bytes_scrubbed(&self) -> u64 {
        self.record_field("data_bytes_scrubbed").unwrap_or(0)
    }

    /// `t_start` from the saved status record — the scrub's original start time,
    /// which `resume` preserves and a fresh `start` replaces.
    fn record_t_start(&self) -> u64 {
        self.record_field("t_start")
            .expect("record must carry t_start")
    }

    /// Parse a single `key:value` field from the pipe-delimited status record.
    fn record_field(&self, key: &str) -> Option<u64> {
        let record = self.read_record();
        record
            .split('|')
            .find_map(|f| f.trim().strip_prefix(&format!("{key}:")))
            .and_then(|v| v.trim().parse().ok())
    }

    /// A device-mapper shim that delays every read, so a scrub started against
    /// it stays running long enough to be observed.
    fn attach_slow_device(&mut self, delay_ms: u32) -> String {
        let name = format!("das-scrub-it-slow-{}", std::process::id());
        let sectors = must("blockdev", &["--getsz", &self.loop_dev])
            .trim()
            .to_string();
        // btrfs must forget the raw loop device, or mounts and scrubs resolve
        // to it instead of the delayed mapping.
        let _ = run("btrfs", &["device", "scan", "--forget", &self.loop_dev]);
        must(
            "dmsetup",
            &[
                "create",
                &name,
                "--table",
                &format!("0 {sectors} delay {} 0 {delay_ms}", self.loop_dev),
            ],
        );
        self.dm_name = Some(name.clone());
        format!("/dev/mapper/{name}")
    }

    /// Change the per-read delay of the device from [`Rig::attach_slow_device`]
    /// in place (suspend, reload, resume), so a resume after the stop does not
    /// crawl through the delay the stop needed.
    fn set_slow_delay(&self, delay_ms: u32) {
        let name = self.dm_name.as_deref().expect("no slow device attached");
        let sectors = must("blockdev", &["--getsz", &self.loop_dev])
            .trim()
            .to_string();
        must("dmsetup", &["suspend", name]);
        must(
            "dmsetup",
            &[
                "reload",
                name,
                "--table",
                &format!("0 {sectors} delay {} 0 {delay_ms}", self.loop_dev),
            ],
        );
        must("dmsetup", &["resume", name]);
    }

    /// The progress socket `btrfs scrub start` creates beside the record. A
    /// scrub process killed by a signal it does not handle leaves it behind.
    fn progress_socket(&self) -> PathBuf {
        PathBuf::from(format!("/var/lib/btrfs/scrub.progress.{}", self.uuid))
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        let mnt = self.mount_point.to_str().unwrap().to_string();
        // Cancel anything still scrubbing, then unmount (possibly twice —
        // a test may have mounted it itself).
        let _ = run("btrfs", &["scrub", "cancel", &mnt]);
        // Let a dying scrub daemon let go first, then retry: one `umount` that
        // meets it fails with "target is busy" and, with the mount still
        // there, so would `losetup -d` and the cleanup after it.
        let _ = self.wait_mount_idle(std::time::Duration::from_secs(60));
        for _ in 0..20 {
            if !run("mountpoint", &["-q", &mnt]).0 {
                break;
            }
            let _ = run("umount", &[&mnt]);
            std::thread::sleep(std::time::Duration::from_millis(250));
        }
        if let Some(name) = &self.dm_name {
            let _ = run("dmsetup", &["remove", name]);
        }
        let _ = run("btrfs", &["device", "scan", "--forget", &self.loop_dev]);
        let _ = run("losetup", &["-d", &self.loop_dev]);
        // Do not leave a record for a UUID that no longer exists.
        let _ = std::fs::remove_file(self.status_record());
        let _ = std::fs::remove_file(self.progress_socket());
        let _ = std::fs::remove_file(&self.image);
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Config pointing the engine at the rig and nothing else.
fn rig_config(rig: &Rig) -> Config {
    let mut config = Config::default();
    config.das.mount_opts = "noatime".into();
    config.email.enabled = false; // never send mail from a test
    config.targets.push(Target {
        label: "loopback-rig".into(),
        serial: String::new(),
        serials: Vec::new(),
        mount_uuid: Some(rig.uuid.clone()),
        mount: rig.mount_point.to_string_lossy().to_string(),
        role: TargetRole::Primary,
        retention: Retention::default(),
        display_name: "loopback rig".into(),
        esp_partuuid: None,
    });
    config.scrub.targets = vec!["loopback-rig".into()];
    config
}

/// Prints everything the engine reports, so `--nocapture` yields a transcript.
struct Echo;
impl ProgressCallback for Echo {
    fn on_stage(&self, stage: &str, total: u64) {
        println!("  [stage] {stage} ({total} steps)");
    }
    fn on_progress(&self, current: u64, total: u64, message: &str) {
        println!("  [{current}/{total}] {message}");
    }
    fn on_throughput(&self, _: u64) {}
    fn on_log(&self, level: LogLevel, message: &str) {
        println!("  [{level:?}] {message}");
    }
    fn on_complete(&self, success: bool, summary: &str) {
        println!("  [done ok={success}] {summary}");
    }
}

/// Set an env var for the duration of `f` (tests run single-threaded).
fn with_env<R>(key: &str, value: &str, f: impl FnOnce() -> R) -> R {
    let previous = std::env::var(key).ok();
    // SAFETY: this test binary is run with --test-threads=1.
    unsafe { std::env::set_var(key, value) };
    let out = f();
    unsafe {
        match previous {
            Some(v) => std::env::set_var(key, v),
            None => std::env::remove_var(key),
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// Full pass over a real filesystem: mount by UUID, verify, scrub, parse,
/// persist, unmount — then the same again with an aborted record in the way,
/// which must be cleared with `-f` and produce a genuinely fresh scrub.
#[test]
#[ignore = "requires root; creates loop devices and runs real scrubs"]
fn loopback_full_pass_then_forced_recovery_from_aborted_record() {
    assert!(is_root(), "must run as root");
    let rig = Rig::new("pass");
    let config = rig_config(&rig);
    let state_file = rig.dir.join("scrub-state.json");
    let rig_pause = rig.dir.join("das-scrub-pause");

    println!("== rig: uuid={} loop={} ==", rig.uuid, rig.loop_dev);
    assert!(
        !run("mountpoint", &["-q", rig.mount_point.to_str().unwrap()]).0,
        "rig must start unmounted — the engine owns the mount"
    );

    // ---- pass 1: the ordinary path -------------------------------------
    println!("== pass 1: ordinary scrub ==");
    // The rig's own pause request (bd DAS-Backup-Manager-su1b.15): never the
    // host's /run/das-scrub-pause, which a pass reads and may remove.
    let pass = with_env(
        "DAS_SCRUB_PAUSE_REQUEST",
        rig_pause.to_str().unwrap(),
        || {
            with_env("DAS_SCRUB_STATE", state_file.to_str().unwrap(), || {
                scrub::run_scrub_pass(&config, &|| Ok(config.clone()), &Echo)
                    .expect("pass must run")
            })
        },
    );

    assert_eq!(pass.status, PassStatus::Completed);
    assert_eq!(pass.results.len(), 1);
    let result = &pass.results[0];
    assert!(result.ok(), "expected a clean scrub, got {result:?}");
    assert_eq!(result.outcome, Some(ScrubOutcome::Finished));
    assert_eq!(result.fsuuid, rig.uuid);
    assert!(
        result.bytes_scrubbed > 300 * 1024 * 1024,
        "expected the seeded 300 MiB to be scrubbed, got {}",
        result.bytes_scrubbed
    );
    assert!(result.mounted_by_engine, "the engine must own the mount");
    assert!(pass.success());

    // The engine unmounted what it mounted.
    assert!(
        !run("mountpoint", &["-q", rig.mount_point.to_str().unwrap()]).0,
        "engine must unmount the target when done"
    );

    // State landed, readable without the filesystem mounted.
    let state = scrub::load_state_from(&state_file).expect("state must parse");
    let fs_state = state
        .filesystems
        .get(&rig.uuid)
        .expect("state keyed by FS UUID");
    assert_eq!(fs_state.target_label, "loopback-rig");
    assert!(fs_state.last_attempt.ok);
    assert_eq!(fs_state.last_attempt.outcome, "finished");
    let first_success = fs_state.last_success_epoch.expect("success recorded");
    let mode = std::fs::metadata(&state_file)
        .unwrap()
        .permissions()
        .readonly();
    assert!(!mode);
    println!("  state: last_success_epoch={first_success}");

    // ---- pass 2: an aborted record is in the way ------------------------
    println!("== pass 2: aborted record present ==");
    // Begun an hour ago: a resume can still finish as one complete pass.
    let forged_start = now_secs() - 3600;
    rig.forge_aborted_record(forged_start);
    assert!(rig.read_record().contains("finished:0"));

    // With nothing running, the engine must decide to RESUME (bd -292): an
    // aborted record carries a resumable position, so continuing it is
    // preferred over restarting from zero.
    rig.with_temporary_mount(|mnt| {
        assert_eq!(
            live_scrub_state(mnt.to_str().unwrap(), &rig.uuid),
            LiveScrubState::NotRunning,
            "no scrub should be running on the idle rig"
        );
        match scrub::decide_scrub_start_mode(&rig.uuid, mnt.to_str().unwrap()) {
            ScrubStartMode::Resume { reason } => println!("  decision: RESUME — {reason}"),
            other => panic!("aborted record with nothing running must resume, not {other:?}"),
        }
    });

    // The rig's own pause request (bd DAS-Backup-Manager-su1b.15): never the
    // host's /run/das-scrub-pause, which a pass reads and may remove.
    let pass2 = with_env(
        "DAS_SCRUB_PAUSE_REQUEST",
        rig_pause.to_str().unwrap(),
        || {
            with_env("DAS_SCRUB_STATE", state_file.to_str().unwrap(), || {
                scrub::run_scrub_pass(&config, &|| Ok(config.clone()), &Echo)
                    .expect("pass must run")
            })
        },
    );
    let result2 = &pass2.results[0];
    // The invariant an aborted record must satisfy: it must NOT wedge scrubs.
    // Whether the forged position is accepted by `btrfs scrub resume` or falls
    // back to a fresh `start -f` (the forged `last_physical` may not match real
    // on-disk state), the pass must recover to a clean Finished either way —
    // that is what "an aborted record cannot block this filesystem" means.
    // Continuation from a *real* interrupted position is proven separately by
    // `interrupted_scrub_resumes_across_unmount`, where the position is genuine.
    assert!(
        result2.ok(),
        "an aborted record must not wedge the scrub — got {result2:?}"
    );
    assert_eq!(result2.outcome, Some(ScrubOutcome::Finished));
    let _ = first_success; // freshness is no longer pass 2's concern — see below

    // The falsifiable proof that the ENGINE (run_btrfs_scrub) actually issued a
    // RESUME, not a fresh start: resume preserves the interrupted record's
    // `t_start`, whereas `btrfs scrub start` stamps a new one. The forged
    // record's `t_start` is an hour old; a resumed completion inherits
    // it, a restarted one would carry ~now. This is the assertion that goes RED
    // if the Resume arm is reverted to a force-start — the runner dispatch is
    // otherwise invisible, because a forged near-complete position finishes
    // cleanly either way.
    assert_eq!(
        result2.started_epoch, forged_start,
        "engine must RESUME (preserving the forged t_start), not restart fresh — \
         got started_epoch {}",
        result2.started_epoch
    );

    // The finish is when btrfs wrote the record, not the forged start plus
    // the time worked (bd DAS-Backup-Manager-zyz6).
    assert!(
        result2.finished_epoch >= forged_start + 3600,
        "a resumed scrub finished now, not at {}",
        result2.finished_epoch
    );

    // ---- pass 3: the interrupted scrub is too old to resume ---------------
    println!("== pass 3: aborted record from 2023 ==");
    rig.forge_aborted_record(1_700_000_000); // 2023-11-14
    let pass3 = with_env(
        "DAS_SCRUB_PAUSE_REQUEST",
        rig_pause.to_str().unwrap(),
        || {
            with_env("DAS_SCRUB_STATE", state_file.to_str().unwrap(), || {
                scrub::run_scrub_pass(&config, &|| Ok(config.clone()), &Echo)
                    .expect("pass must run")
            })
        },
    );
    let result3 = &pass3.results[0];
    assert!(result3.ok(), "a fresh scrub must be clean: {result3:?}");
    assert!(
        result3.started_epoch >= forged_start + 3600,
        "past 72 h the engine must start afresh, not resume: started_epoch {}",
        result3.started_epoch
    );

    // ---- pass 4: an interrupted record from a clock that was ahead --------
    // btrfs starts over it by itself when the kernel is idle, so it does not
    // wedge the scrub (bd DAS-Backup-Manager-su1b.39).
    println!("== pass 4: aborted record from the future ==");
    rig.forge_aborted_record(now_secs() + 3600);
    rig.with_temporary_mount(|mnt| {
        let mnt = mnt.to_str().unwrap();
        assert_eq!(
            scrub::decide_scrub_start_mode(&rig.uuid, mnt),
            ScrubStartMode::Normal,
            "an impossible record is not resumed"
        );
    });
    let pass4 = with_env(
        "DAS_SCRUB_PAUSE_REQUEST",
        rig_pause.to_str().unwrap(),
        || {
            with_env("DAS_SCRUB_STATE", state_file.to_str().unwrap(), || {
                scrub::run_scrub_pass(&config, &|| Ok(config.clone()), &Echo)
                    .expect("pass must run")
            })
        },
    );
    let result4 = &pass4.results[0];
    assert!(result4.ok(), "a fresh scrub must be clean: {result4:?}");
    assert!(
        result4.started_epoch <= now_secs(),
        "the record must be the fresh scrub's: {result4:?}"
    );
    println!("== all four passes OK ==");
}

/// The load-bearing claim of bd DAS-Backup-Manager-292: a scrub interrupted
/// mid-pass RESUMES from its saved position on the next run rather than
/// restarting from zero — and the position survives an unmount/remount cycle,
/// which is the case that matters for the DAS targets (unmounted between runs
/// by design). This is the honest counter-test: the interrupted position is
/// genuine (a real scrub cancelled mid-flight), not a forged record.
///
/// Reproduces, in-tree, the manual experiment run on 2026-09-09 that observed
/// `data_bytes_scrubbed` advancing 997 MB → 9.58 GB across the cycle.
#[test]
#[ignore = "requires root; creates loop devices and issues real scrubs"]
fn interrupted_scrub_resumes_across_unmount() {
    assert!(is_root(), "must run as root");
    // 3 GiB image, 2 GiB of incompressible data. The pass is made slow by a
    // dm-delay device, NOT by `scrub_speed_max`: on kernel 7.3.5 that knob
    // reads back the value written yet does not throttle (2.6 GB scrubbed in
    // under 1 s), so the scrub finished before the cancel and the final
    // assertion passed or failed by luck (bd DAS-Backup-Manager-uk3v.9).
    let mut rig = Rig::new_sized("resume", 3);
    rig.fill_incompressible_gib(2);
    let slow_dev = rig.attach_slow_device(RESUME_READ_DELAY_MS);
    let mnt = rig.mount_point.to_string_lossy().to_string();
    must("mount", &[&slow_dev, &mnt]);

    // Start a real scrub, let it make progress, then stop it to freeze a real
    // partial position. A clean `btrfs scrub cancel` records `canceled:1
    // finished:1`; `mark_record_aborted` then rewrites the terminal flags to
    // the crash signature `canceled:0 finished:0` — deterministically
    // producing an *aborted* record on top of a genuine mid-pass position,
    // which is what a reboot/unmount kill leaves behind (and what a cancel race
    // produces only unreliably).
    // NOT `must`/`Command::output()`: `btrfs scrub start` (without -B) forks a
    // daemon that inherits stdout/stderr, so reading them to EOF blocks until
    // the whole scrub finishes — which would defeat the delay and leave
    // nothing to cancel mid-flight. Null the descriptors, wait only for the
    // direct child. (Same trap and remedy as `live_scrub_is_never_force_restarted`.)
    let start = Command::new("btrfs")
        .args(["scrub", "start", &mnt])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .expect("spawn btrfs scrub start");
    assert!(start.success(), "background scrub failed to start");
    // Sleep well past the metadata/system-chunk phase (data_bytes stays 0 for
    // the first few seconds), then require the scrub to still be running: the
    // cancel must land mid-data or the test proves nothing about a resume.
    std::thread::sleep(std::time::Duration::from_secs(RESUME_RUN_SECS));
    let live = live_scrub_state(&mnt, &rig.uuid);
    // Settle, not just cancel: the daemon writes the record and exits after
    // the kernel stops the scrub, and the reads and the unmount below need both.
    rig.cancel_scrub_and_settle();
    assert_eq!(
        live,
        LiveScrubState::Running,
        "the scrub was not running {RESUME_RUN_SECS} s in (state {live:?}), so the cancel \
         would not interrupt it and a resume would prove nothing; the scrub finished or \
         failed before the cancel (slow device {slow_dev}, {RESUME_READ_DELAY_MS} ms/read); \
         record:\n{}",
        rig.read_record()
    );
    assert!(
        rig.read_record().contains("canceled:1"),
        "the cancel did not catch a running scrub (record lacks canceled:1):\n{}",
        rig.read_record()
    );
    let bytes_at_cancel = rig.bytes_scrubbed();
    assert!(
        bytes_at_cancel > 0,
        "scrub must have made real progress before cancel (got {bytes_at_cancel})"
    );
    let t_start_at_cancel = rig.record_t_start();
    println!("  stopped at {bytes_at_cancel} bytes, t_start={t_start_at_cancel}");

    // The DAS case: the filesystem is unmounted between runs. Prove the saved
    // position (host-side, keyed by FS UUID) survives an unmount/remount, and
    // stamp the crash signature onto it while it is unmounted.
    rig.umount_when_idle();
    assert!(
        rig.status_record().exists(),
        "scrub.status.<uuid> must persist on the host root while unmounted"
    );
    rig.mark_record_aborted();
    must("mount", &[&slow_dev, &mnt]);
    assert!(
        rig.read_record().contains("finished:0") && rig.read_record().contains("canceled:0"),
        "the interrupted record must read as aborted after remount"
    );

    // The engine must now decide to RESUME, and the pass must continue from the
    // cancelled position — not restart. Two independent proofs of continuation:
    //   1. t_start is PRESERVED (a fresh start would stamp a new one)
    //   2. the finished pass scrubbed MORE than was done at cancel, i.e. it
    //      picked up the remainder rather than re-doing the whole filesystem
    match scrub::decide_scrub_start_mode(&rig.uuid, &mnt) {
        ScrubStartMode::Resume { .. } => println!("  decision: RESUME (correct)"),
        other => panic!("a genuine interrupted scrub must resume, not {other:?}"),
    }
    must("btrfs", &["scrub", "resume", "-B", &mnt]);

    let rec = rig.read_record();
    assert!(
        rec.contains("finished:1"),
        "resumed scrub must run to completion, got:\n{rec}"
    );
    let t_start_after = rig.record_t_start();
    assert_eq!(
        t_start_after, t_start_at_cancel,
        "resume must PRESERVE the original t_start ({t_start_at_cancel}); a fresh \
         start would have replaced it (got {t_start_after})"
    );
    let bytes_final = rig.bytes_scrubbed();
    assert!(
        bytes_final > bytes_at_cancel,
        "resume must continue past the interrupted position: {bytes_at_cancel} \
         (at cancel) -> {bytes_final} (finished) — this is the 997MB->9.58GB \
         advance observed in the manual experiment"
    );
    println!(
        "  resumed to completion; t_start preserved at {t_start_after}; \
         bytes {bytes_at_cancel} -> {bytes_final}"
    );
    let _ = run("btrfs", &["scrub", "cancel", &mnt]); // tidy; already finished, so ignore
    println!("== resume-across-unmount verified ==");
}

/// Per-read delay of the dm-delay device the resume test scrubs through.
const RESUME_READ_DELAY_MS: u32 = 100;
/// Seconds the resume test lets the scrub run before cancelling it.
const RESUME_RUN_SECS: u64 = 8;

/// A scrub started by somebody else must never be resumed or restarted over:
/// hours of work would be thrown away. The engine must return `Normal` and let
/// the plain start fail loudly instead.
#[test]
#[ignore = "requires root; creates loop and device-mapper devices"]
fn live_scrub_is_never_force_restarted() {
    assert!(is_root(), "must run as root");
    let mut rig = Rig::new("live");

    // Delay every read so the scrub stays running while we inspect it.
    let slow_dev = rig.attach_slow_device(400);
    let mnt = rig.mount_point.to_string_lossy().to_string();
    must("mount", &[&slow_dev, &mnt]);
    println!("== rig mounted via {slow_dev} (400ms/read) ==");

    // Start a real background scrub.
    //
    // Deliberately NOT `Command::output()`: `btrfs scrub start` forks a daemon
    // that inherits stdout/stderr, so reading them to EOF blocks until the
    // whole scrub finishes — which would defeat the point of this test. Null
    // the descriptors and wait only for the direct child.
    let status = Command::new("btrfs")
        .args(["scrub", "start", &mnt])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .expect("spawn btrfs scrub start");
    assert!(status.success(), "background scrub failed to start");
    println!("  background scrub started");

    // Wait for the kernel to report it, so the assertion is not racing.
    let mut state = LiveScrubState::Unknown;
    for _ in 0..40 {
        state = live_scrub_state(&mnt, &rig.uuid);
        if state == LiveScrubState::Running {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
    assert_eq!(
        state,
        LiveScrubState::Running,
        "expected a live scrub on the delayed device"
    );
    println!("  live_scrub_state = Running");

    // Now put an aborted record in place as well — the one condition that
    // would otherwise trigger a resume. Liveness must still win.
    rig.forge_aborted_record(now_secs() - 3600);
    match scrub::decide_scrub_start_mode(&rig.uuid, &mnt) {
        ScrubStartMode::Normal => println!("  decision: NORMAL (correct — a scrub is running)"),
        other => panic!("must not resume over a running scrub, but chose {other:?}"),
    }

    // And confirm why that matters: btrfs itself refuses a plain start here.
    let (ok, text) = run("btrfs", &["scrub", "start", "-B", &mnt]);
    assert!(!ok, "btrfs should refuse to start a second scrub");
    assert!(
        text.contains("already running"),
        "expected 'already running', got: {text}"
    );
    println!("  plain start correctly refused: {}", text.trim());

    must("btrfs", &["scrub", "cancel", &mnt]);
    println!("== live-scrub protection verified ==");
}

// A live loopback test reproducing a genuine `Command::spawn()` failure for
// `btrfs scrub start` (the `bd DAS-Backup-Manager-18p` review scenario) was
// attempted here and removed: shadowing "btrfs" earlier in `PATH` with a
// non-executable stub, a directory, or a script with a broken `#!`
// interpreter all failed to force a spawn error — verified empirically
// (`std::process::Command`'s PATH search, like glibc's `execvp`, silently
// continues past `EACCES`/bad-interpreter entries to the next `PATH`
// component and finds the real `/usr/bin/btrfs` regardless). Reliably
// forcing this at the OS level would require either touching the real
// system `btrfs` binary (unsafe on a host with other live scrubs and
// mounted filesystems) or breaking `PATH` so thoroughly that `mount`/
// `findmnt`/`umount` fail too, which changes the scenario to "the mount
// step failed", not "resolution and mounting succeeded but only the scrub
// spawn failed". `exit_code_for_pass_spawn_failure_on_all_targets_is_nonzero`
// in `indexer/src/main.rs` is the unit-test proof instead, per the
// reviewer's own explicit fallback for exactly this case.

// ---------------------------------------------------------------------------
// Which stop leaves a resumable record (bd DAS-Backup-Manager-su1b.2, step A1)
// ---------------------------------------------------------------------------
//
// A scrub that yields to a backup must be stopped in a way that leaves a record
// `btrfs scrub resume` continues from. Each test below stops a real
// `btrfs scrub start -B -c 2 -n 0` (the engine's best-effort invocation; on
// all-mq-deadline disks it passes `-c 1 -n 0` instead, bd su1b.5; as a direct
// child: the process `stop_child` signals) by one method, unmounts, remounts,
// and resumes. The assertions pin what was observed on kernel 7.3.5 with
// btrfs-progs v7.3; another kernel or progs version may differ, and every
// message carries the raw records so a red run says how.

/// How the running scrub is stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StopMethod {
    /// SIGINT to the `btrfs scrub start -B` process.
    Sigint,
    /// SIGTERM to it (what `stop_child` sends first).
    Sigterm,
    /// `btrfs scrub cancel <mnt>` from another process.
    Cancel,
}

/// Everything one stop-then-resume run observed.
#[derive(Debug)]
struct StopObservation {
    method: StopMethod,
    /// How the scrub process ended: `exit=N` or `signal=N`.
    child_end: String,
    /// Stop request to reap, in milliseconds.
    stop_ms: u128,
    /// `btrfs scrub status` liveness after the reap, before the unmount.
    live_after_reap: LiveScrubState,
    record_at_stop: String,
    canceled_at_stop: Option<u64>,
    finished_at_stop: Option<u64>,
    bytes_at_stop: u64,
    last_physical_at_stop: u64,
    t_start_at_stop: Option<u64>,
    /// The record is byte-identical before and after the unmount.
    record_survived_unmount: bool,
    progress_socket_left: bool,
    /// `decide_scrub_start_mode` chose `Resume` after the remount.
    decision_resume: bool,
    resume_ok: bool,
    resume_output: String,
    record_after: String,
    canceled_after: Option<u64>,
    finished_after: Option<u64>,
    bytes_after: u64,
    t_start_after: Option<u64>,
    /// `data_bytes_scrubbed` of a clean full pass of the same image.
    baseline_bytes: u64,
}

impl StopObservation {
    fn line(&self) -> String {
        format!(
            "A1-RESULT method={:?} child_end={} stop_ms={} live_after_reap={:?} \
             at_stop[canceled={:?} finished={:?} bytes={} last_physical={} t_start={:?}] \
             survived_unmount={} progress_socket_left={} decide={} resume_ok={} \
             after[canceled={:?} finished={:?} bytes={} t_start={:?}] baseline={} \
             over_baseline={}",
            self.method,
            self.child_end,
            self.stop_ms,
            self.live_after_reap,
            self.canceled_at_stop,
            self.finished_at_stop,
            self.bytes_at_stop,
            self.last_physical_at_stop,
            self.t_start_at_stop,
            self.record_survived_unmount,
            self.progress_socket_left,
            if self.decision_resume {
                "Resume"
            } else {
                "Normal"
            },
            self.resume_ok,
            self.canceled_after,
            self.finished_after,
            self.bytes_after,
            self.t_start_after,
            self.baseline_bytes,
            self.bytes_after as i64 - self.baseline_bytes as i64,
        )
    }

    /// The result line plus the raw records, for assertion messages.
    fn records(&self) -> String {
        format!(
            "{}\nrecord at stop:\n{}\nresume output:\n{}\nrecord after resume:\n{}",
            self.line(),
            self.record_at_stop,
            self.resume_output,
            self.record_after
        )
    }

    /// The resume continued from the stop: it finished, kept the original
    /// start time, covered at least a full pass, and counted clearly less than
    /// a restart from zero on top of the stopped segment would have.
    fn resume_continued(&self) -> bool {
        self.resume_ok
            && self.finished_after == Some(1)
            && self.canceled_after == Some(0)
            && self.t_start_after.is_some()
            && self.t_start_after == self.t_start_at_stop
            && self.bytes_after >= self.baseline_bytes
            && self.bytes_after < self.baseline_bytes + self.bytes_at_stop / 2
    }
}

/// Per-read delay while the scrub that is stopped runs.
const STOP_READ_DELAY_MS: u32 = 100;
/// Data the stopped pass must have recorded before the stop: well past the
/// first data chunk, and well short of the whole 2.3 GiB pass.
const STOP_AFTER_BYTES: u64 = 1280 * 1024 * 1024;
/// Longest wait for the stopped scrub process to be reaped.
const STOP_REAP_LIMIT: std::time::Duration = std::time::Duration::from_secs(60);

fn record_u64(record: &str, key: &str) -> Option<u64> {
    record
        .split('|')
        .find_map(|f| f.trim().strip_prefix(&format!("{key}:")))
        .and_then(|v| v.trim().parse().ok())
}

/// Stop a running engine-shaped scrub by `method`, unmount, remount, resume
/// with the engine's resume invocation, and report what each step saw.
fn stop_then_resume(method: StopMethod, tag: &str) -> StopObservation {
    use std::os::unix::process::ExitStatusExt;
    use std::time::{Duration, Instant};

    let mut rig = Rig::new_sized(tag, 3);
    rig.fill_incompressible_gib(2);
    let mnt = rig.mount_point.to_string_lossy().to_string();

    // A clean full pass of the image, undelayed: the yardstick a resumed pass
    // must reach (never less: nothing skipped).
    must("mount", &[&rig.loop_dev, &mnt]);
    must("btrfs", &["scrub", "start", "-B", &mnt]);
    let baseline_bytes = rig.bytes_scrubbed();
    rig.umount_when_idle();
    // The baseline's finished record must not pass for the stopped pass's
    // progress below; the stopped pass starts with no record at all.
    std::fs::remove_file(rig.status_record()).expect("remove the baseline record");
    assert!(
        baseline_bytes > 2 * 1024 * 1024 * 1024,
        "baseline pass scrubbed only {baseline_bytes} bytes"
    );

    let slow_dev = rig.attach_slow_device(STOP_READ_DELAY_MS);
    must("mount", &[&slow_dev, &mnt]);

    let stderr = std::fs::File::create(rig.dir.join("scrub.stderr")).expect("stderr file");
    let mut child = Command::new("btrfs")
        .args(["scrub", "start", "-B", "-c", "2", "-n", "0", &mnt])
        .stdout(std::process::Stdio::null())
        .stderr(stderr)
        .spawn()
        .expect("spawn btrfs scrub start -B");

    // Stop on evidence: this pass's record shows a position and more data
    // scrubbed than one chunk, so a resume that continued and one that
    // restarted from zero differ by more than the re-scrubbed chunk.
    // The baseline's record is gone, so any unfinished record is this pass's.
    let deadline = Instant::now() + Duration::from_secs(180);
    loop {
        let rec = rig.read_record();
        if record_u64(&rec, "data_bytes_scrubbed").unwrap_or(0) >= STOP_AFTER_BYTES
            && record_u64(&rec, "last_physical").unwrap_or(0) > 0
            && record_u64(&rec, "finished") == Some(0)
        {
            break;
        }
        assert!(
            child.try_wait().expect("try_wait").is_none(),
            "the scrub ended before it recorded {STOP_AFTER_BYTES} bytes:\n{rec}"
        );
        assert!(
            Instant::now() < deadline,
            "{STOP_AFTER_BYTES} bytes not recorded in 180 s:\n{rec}"
        );
        std::thread::sleep(Duration::from_millis(250));
    }
    assert!(
        child.try_wait().expect("try_wait").is_none(),
        "the scrub finished before the stop:\n{}",
        rig.read_record()
    );
    assert_eq!(
        live_scrub_state(&mnt, &rig.uuid),
        LiveScrubState::Running,
        "the scrub must be running when it is stopped"
    );

    let stopped_at = Instant::now();
    match method {
        StopMethod::Sigint | StopMethod::Sigterm => {
            let sig = if method == StopMethod::Sigint {
                libc::SIGINT
            } else {
                libc::SIGTERM
            };
            // SAFETY: signalling a child this test started and has not reaped.
            let rc = unsafe { libc::kill(child.id() as libc::pid_t, sig) };
            assert_eq!(rc, 0, "kill failed");
        }
        StopMethod::Cancel => {
            let (ok, text) = run("btrfs", &["scrub", "cancel", &mnt]);
            assert!(ok, "btrfs scrub cancel failed: {text}");
        }
    }
    let status = loop {
        if let Some(s) = child.try_wait().expect("try_wait") {
            break s;
        }
        if stopped_at.elapsed() > STOP_REAP_LIMIT {
            let _ = child.kill();
            let s = child.wait().expect("wait");
            panic!("the scrub process outlived the stop by 60 s and was killed ({s:?})");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let stop_ms = stopped_at.elapsed().as_millis();
    let child_end = match (status.code(), status.signal()) {
        (Some(c), _) => format!("exit={c}"),
        (None, Some(s)) => format!("signal={s}"),
        _ => "unknown".to_string(),
    };

    // The kernel scrub must have stopped before anything unmounts.
    let mut live_after_reap = LiveScrubState::Unknown;
    for _ in 0..120 {
        live_after_reap = live_scrub_state(&mnt, &rig.uuid);
        if live_after_reap == LiveScrubState::NotRunning {
            break;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    assert!(
        rig.wait_mount_idle(Duration::from_secs(60)),
        "something still holds {mnt} after the stop"
    );

    let record_at_stop = rig.read_record();
    let progress_socket_left = rig.progress_socket().exists();

    // The DAS case: the target is unmounted between the stop and the resume.
    rig.umount_when_idle();
    let record_survived_unmount = rig.read_record() == record_at_stop;
    rig.set_slow_delay(0);
    must("mount", &[&slow_dev, &mnt]);
    let decision_resume = matches!(
        scrub::decide_scrub_start_mode(&rig.uuid, &mnt),
        ScrubStartMode::Resume { .. }
    );
    let (resume_ok, resume_output) = run(
        "btrfs",
        &["scrub", "resume", "-B", "-c", "2", "-n", "0", &mnt],
    );
    let record_after = rig.read_record();

    let obs = StopObservation {
        method,
        child_end,
        stop_ms,
        live_after_reap,
        canceled_at_stop: record_u64(&record_at_stop, "canceled"),
        finished_at_stop: record_u64(&record_at_stop, "finished"),
        bytes_at_stop: record_u64(&record_at_stop, "data_bytes_scrubbed").unwrap_or(0),
        last_physical_at_stop: record_u64(&record_at_stop, "last_physical").unwrap_or(0),
        t_start_at_stop: record_u64(&record_at_stop, "t_start"),
        record_survived_unmount,
        progress_socket_left,
        decision_resume,
        resume_ok,
        resume_output: resume_output.trim().to_string(),
        canceled_after: record_u64(&record_after, "canceled"),
        finished_after: record_u64(&record_after, "finished"),
        bytes_after: record_u64(&record_after, "data_bytes_scrubbed").unwrap_or(0),
        t_start_after: record_u64(&record_after, "t_start"),
        record_after,
        record_at_stop,
        baseline_bytes,
    };
    println!("{}", obs.line());
    rig.umount_when_idle();
    obs
}

/// What every stop method must meet whatever record it leaves: the process is
/// reaped well inside `stop_child`'s 30 s grace, the kernel scrub has stopped
/// before the unmount, the stop landed mid-pass, and the unmount leaves the
/// record as it was.
fn assert_clean_stop(obs: &StopObservation) {
    let all = obs.records();
    assert!(obs.stop_ms < 30_000, "stop took {} ms\n{all}", obs.stop_ms);
    assert_eq!(
        obs.live_after_reap,
        LiveScrubState::NotRunning,
        "kernel scrub still live after the reap\n{all}"
    );
    assert!(
        obs.bytes_at_stop >= STOP_AFTER_BYTES
            && obs.bytes_at_stop + 256 * 1024 * 1024 < obs.baseline_bytes,
        "the stop must land mid-pass\n{all}"
    );
    assert!(
        obs.record_survived_unmount,
        "the unmount changed the record\n{all}"
    );
}

/// What SIGINT and `btrfs scrub cancel` were both seen to leave: progs is
/// alive to write a final record and writes the cancelled shape
/// `canceled:1 finished:1`, exiting 1. `decide_scrub_start_mode` then chooses
/// a fresh start (bd DAS-Backup-Manager-su1b.2: the engine would throw the
/// position away), although `btrfs scrub resume` itself continues from it.
fn assert_cancel_shaped(obs: &StopObservation) {
    let all = obs.records();
    assert_eq!(obs.child_end, "exit=1", "{all}");
    assert_eq!(obs.canceled_at_stop, Some(1), "{all}");
    assert_eq!(obs.finished_at_stop, Some(1), "{all}");
    assert!(!obs.progress_socket_left, "{all}");
    assert!(
        !obs.decision_resume,
        "the engine resumes only canceled:0 finished:0\n{all}"
    );
    assert!(
        obs.resume_continued(),
        "btrfs scrub resume did not continue a cancelled record\n{all}"
    );
}

/// SIGINT: progs's own handler cancels the kernel scrub and records it as
/// cancelled, the same record as `btrfs scrub cancel`.
#[test]
#[ignore = "requires root; creates loop and device-mapper devices and runs real scrubs"]
fn stop_by_sigint_then_resume() {
    assert!(is_root(), "must run as root");
    let obs = stop_then_resume(StopMethod::Sigint, "a1-int");
    assert_clean_stop(&obs);
    assert_cancel_shaped(&obs);
}

/// SIGTERM (what `stop_child` sends first): fatal to progs, the kernel scrub
/// stops with the process, and the record keeps its last periodic write,
/// `canceled:0 finished:0`. The one stop the engine resumes; it leaves the
/// progress socket behind, which neither `btrfs scrub status` nor the resume
/// minds.
#[test]
#[ignore = "requires root; creates loop and device-mapper devices and runs real scrubs"]
fn stop_by_sigterm_then_resume() {
    assert!(is_root(), "must run as root");
    let obs = stop_then_resume(StopMethod::Sigterm, "a1-term");
    assert_clean_stop(&obs);
    let all = obs.records();
    assert_eq!(obs.child_end, "signal=15", "{all}");
    assert_eq!(obs.canceled_at_stop, Some(0), "{all}");
    assert_eq!(obs.finished_at_stop, Some(0), "{all}");
    assert!(obs.last_physical_at_stop > 0, "{all}");
    assert!(obs.progress_socket_left, "{all}");
    assert!(
        obs.decision_resume,
        "the engine must resume a SIGTERM-stopped scrub\n{all}"
    );
    assert!(
        obs.resume_continued(),
        "btrfs scrub resume did not continue the SIGTERM-stopped scrub\n{all}"
    );
}

/// `btrfs scrub cancel` from another process: see [`assert_cancel_shaped`].
#[test]
#[ignore = "requires root; creates loop and device-mapper devices and runs real scrubs"]
fn stop_by_scrub_cancel_then_resume() {
    assert!(is_root(), "must run as root");
    let obs = stop_then_resume(StopMethod::Cancel, "a1-cancel");
    assert_clean_stop(&obs);
    assert_cancel_shaped(&obs);
}

// ---------------------------------------------------------------------------
// The yield on a real scrub (bd DAS-Backup-Manager-su1b.2, step A5)
// ---------------------------------------------------------------------------
//
// A real `btrdasd scrub run` (the test build of the binary, which reads the
// `test-overrides` variables) scrubs a delayed loop device, with its scrub,
// maintenance and claim locks and its state file in the rig's own directory:
// nothing here touches /run's locks. A stand-in backup in its own process
// claims the maintenance lock as backup-run.sh does (claim shared on fd 7,
// maintenance on fd 8, the claim let go once maintenance is held). Each case
// kills a process by its own pid only.

/// The scratch lock directory and state file a yielding pass is run with.
struct PassSite {
    run_dir: PathBuf,
    state: PathBuf,
    config: PathBuf,
}

impl PassSite {
    fn new(rig: &Rig) -> Self {
        let run_dir = rig.dir.join("run");
        std::fs::create_dir_all(&run_dir).expect("run dir");
        let config = rig.dir.join("config.toml");
        std::fs::write(&config, rig_config(rig).to_toml().expect("config to toml"))
            .expect("write config");
        Self {
            state: rig.dir.join("scrub-state.json"),
            config,
            run_dir,
        }
    }
    fn lock(&self, name: &str) -> PathBuf {
        self.run_dir.join(name)
    }
    fn maintenance(&self) -> PathBuf {
        self.lock("das-maintenance.lock")
    }
    fn claim(&self) -> PathBuf {
        self.lock("das-maintenance-claim.lock")
    }
    /// `btrdasd scrub run` on the rig, in the background, its output in
    /// `<rig dir>/<tag>.log`.
    fn start_pass(&self, rig: &Rig, tag: &str) -> Killed {
        let log = std::fs::File::create(rig.dir.join(format!("{tag}.log"))).expect("log");
        let child = Command::new(env!("CARGO_BIN_EXE_btrdasd"))
            .args(["scrub", "run", "--config", self.config.to_str().unwrap()])
            .env("DAS_SCRUB_LOCK", self.lock("das-scrub.lock"))
            .env("DAS_MAINTENANCE_LOCK", self.maintenance())
            .env("DAS_CLAIM_LOCK", self.claim())
            .env("DAS_SCRUB_STATE", &self.state)
            .env("DAS_SCRUB_PAUSE_REQUEST", self.lock("das-scrub-pause"))
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn()
            .expect("spawn btrdasd scrub run");
        Killed(child)
    }
    fn attempt(&self, rig: &Rig) -> Option<scrub::AttemptState> {
        scrub::load_state_from(&self.state)
            .ok()?
            .filesystems
            .get(&rig.uuid)
            .map(|f| f.last_attempt.clone())
    }
}

/// A child killed (SIGKILL) and reaped on drop, so a failed assertion never
/// leaves a pass or a stand-in backup running.
struct Killed(std::process::Child);

impl Killed {
    fn pid(&self) -> i32 {
        self.0.id() as i32
    }
    fn signal(&self, signal: i32) {
        // SAFETY: signalling a child this test started and has not reaped.
        assert_eq!(unsafe { libc::kill(self.pid(), signal) }, 0, "kill failed");
    }
    fn wait_within(&mut self, limit: std::time::Duration) -> std::process::ExitStatus {
        let deadline = std::time::Instant::now() + limit;
        loop {
            if let Some(status) = self.0.try_wait().expect("try_wait") {
                return status;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "still running after {limit:?}"
            );
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }
    fn running(&mut self) -> bool {
        self.0.try_wait().expect("try_wait").is_none()
    }
}

impl Drop for Killed {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// How the stand-in backup behaves.
#[derive(Clone, Copy, PartialEq)]
enum Backup {
    /// Claim, take the maintenance lock, let the claim go, note whether the
    /// target was mounted, hold until `<rig dir>/release`.
    Full,
    /// Claim and hold the claim, never taking the lock.
    ClaimOnly,
}

fn start_backup(rig: &Rig, site: &PassSite, how: Backup) -> Killed {
    for f in ["claimed", "holds", "saw", "release"] {
        let _ = std::fs::remove_file(rig.dir.join(f));
    }
    let script = r#"
        exec 7<>"$1"; flock -s 7; printf 'test-backup pid %s\n' "$$" >"$1"; : >"$4/claimed"
        if [[ $5 == claim-only ]]; then exec sleep 600; fi
        exec 8<>"$2"
        until flock -n 8 7<&-; do sleep 0.2 7<&-; done
        printf 'test-backup pid %s\n' "$$" >"$2"
        : >"$1"; flock -u 7; exec 7<&-
        if mountpoint -q "$3"; then echo mounted >"$4/saw"; else echo unmounted >"$4/saw"; fi
        : >"$4/holds"
        until [[ -e "$4/release" ]]; do sleep 0.1; done
        : >"$2"
    "#;
    let child = Command::new("bash")
        .args([
            "-c",
            script,
            "_",
            site.claim().to_str().unwrap(),
            site.maintenance().to_str().unwrap(),
            rig.mount_point.to_str().unwrap(),
            rig.dir.to_str().unwrap(),
            if how == Backup::ClaimOnly {
                "claim-only"
            } else {
                "full"
            },
        ])
        .spawn()
        .expect("spawn the stand-in backup");
    Killed(child)
}

fn wait_for(limit: std::time::Duration, what: &str, mut f: impl FnMut() -> bool) {
    let deadline = std::time::Instant::now() + limit;
    while !f() {
        assert!(
            std::time::Instant::now() < deadline,
            "timed out after {limit:?} waiting for {what}"
        );
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

/// A rig whose pass is under way: 2 GiB of incompressible data on a delayed
/// device, the clean full-pass byte count, and a pass that has scrubbed some
/// of it.
struct Running {
    rig: Rig,
    site: PassSite,
    pass: Killed,
    baseline_bytes: u64,
    t_start: u64,
}

const YIELD_READ_DELAY_MS: u32 = 100;

fn start_running(tag: &str) -> Running {
    let mut rig = Rig::new_sized(tag, 3);
    rig.fill_incompressible_gib(2);
    let mnt = rig.mount_point.to_string_lossy().to_string();
    must("mount", &[&rig.loop_dev, &mnt]);
    must("btrfs", &["scrub", "start", "-B", &mnt]);
    let baseline_bytes = rig.bytes_scrubbed();
    rig.umount_when_idle();
    std::fs::remove_file(rig.status_record()).expect("remove the baseline record");
    let slow = rig.attach_slow_device(YIELD_READ_DELAY_MS);
    let site = PassSite::new(&rig);
    let mut pass = site.start_pass(&rig, tag);
    wait_for(
        std::time::Duration::from_secs(180),
        "the pass to scrub 256 MiB",
        || {
            assert!(
                pass.running(),
                "the pass ended early: {}",
                log_of(&rig, tag)
            );
            let rec = rig.read_record();
            record_u64(&rec, "data_bytes_scrubbed").unwrap_or(0) >= 256 * 1024 * 1024
                && record_u64(&rec, "finished") == Some(0)
        },
    );
    // The engine mounted the delayed mapping, not the raw loop device.
    let (_, source) = run("findmnt", &["-n", "-o", "SOURCE", "--mountpoint", &mnt]);
    assert!(
        source.contains(slow.trim_start_matches("/dev/mapper/")),
        "the pass mounted {source:?}, not the delayed {slow}"
    );
    let t_start = rig.record_t_start();
    Running {
        rig,
        site,
        pass,
        baseline_bytes,
        t_start,
    }
}

fn log_of(rig: &Rig, tag: &str) -> String {
    std::fs::read_to_string(rig.dir.join(format!("{tag}.log"))).unwrap_or_default()
}

/// The end every case must reach: the filesystem scrubbed to the end by a
/// resume of the same pass (its original start kept), never less than a
/// clean full pass.
fn assert_resumed_to_the_end(r: &Running, tag: &str) {
    let rec = r.rig.read_record();
    println!(
        "--- {tag}: pass log ---\n{}--- record ---\n{rec}",
        log_of(&r.rig, tag)
    );
    assert_eq!(
        record_u64(&rec, "finished"),
        Some(1),
        "{rec}\n{}",
        log_of(&r.rig, tag)
    );
    assert_eq!(record_u64(&rec, "canceled"), Some(0), "{rec}");
    assert_eq!(
        r.rig.record_t_start(),
        r.t_start,
        "resumed, not restarted: {rec}"
    );
    assert!(record_u64(&rec, "t_resumed").unwrap_or(0) > 0, "{rec}");
    let bytes = r.rig.bytes_scrubbed();
    assert!(
        bytes >= r.baseline_bytes,
        "resumed pass scrubbed {bytes} bytes, a full pass {}",
        r.baseline_bytes
    );
    let attempt = r.site.attempt(&r.rig).expect("an attempt is filed");
    assert_eq!(attempt.outcome, "finished", "{attempt:?}");
    assert!(attempt.ok, "{attempt:?}");
    assert!(
        !run("mountpoint", &["-q", r.rig.mount_point.to_str().unwrap()]).0,
        "the pass unmounts what it mounted"
    );
}

/// The acceptance shape on a loop rig: a backup claims while the pass
/// scrubs; the pass stops, unmounts and lets go (the backup finds the target
/// unmounted and holds the lock alone), files `yielded`, waits, and resumes
/// the same filesystem to the end once the backup is done.
#[test]
#[ignore = "requires root; creates loop and device-mapper devices and runs real scrubs"]
fn a_real_pass_yields_to_a_backup_and_resumes_to_the_end() {
    assert!(is_root(), "must run as root");
    let tag = "yield";
    let mut r = start_running(tag);
    let mut backup = start_backup(&r.rig, &r.site, Backup::Full);
    wait_for(
        std::time::Duration::from_secs(120),
        "the backup to hold the lock",
        || r.rig.dir.join("holds").exists(),
    );
    assert_eq!(
        std::fs::read_to_string(r.rig.dir.join("saw"))
            .unwrap()
            .trim(),
        "unmounted",
        "the backup found the target mounted under it"
    );
    assert!(r.pass.running(), "the pass waits, it does not end");
    let attempt = r.site.attempt(&r.rig).expect("a yielded record");
    assert_eq!(attempt.outcome, "yielded", "{attempt:?}");
    assert!(attempt.is_live(), "{attempt:?}");
    assert_eq!(
        attempt.yielded_to.as_deref(),
        Some(format!("test-backup pid {}", backup.pid()).as_str())
    );
    let rec = r.rig.read_record();
    assert_eq!(
        (record_u64(&rec, "canceled"), record_u64(&rec, "finished")),
        (Some(0), Some(0)),
        "the stop left a resumable record: {rec}"
    );
    // The resume need not crawl through the delay the stop needed.
    r.rig.set_slow_delay(0);
    std::fs::write(r.rig.dir.join("release"), "").unwrap();
    backup.wait_within(std::time::Duration::from_secs(30));
    let status = r.pass.wait_within(std::time::Duration::from_secs(600));
    assert!(status.success(), "{status:?}\n{}", log_of(&r.rig, tag));
    let log = log_of(&r.rig, tag);
    assert!(
        log.contains("giving the DAS maintenance lock up to test-backup pid"),
        "{log}"
    );
    assert!(log.contains("Resuming interrupted scrub"), "{log}");
    assert_resumed_to_the_end(&r, tag);
}

/// A-F1: a claimant SIGKILLed right after it claimed (before or after the
/// pass saw it): the pass finishes to the end.
#[test]
#[ignore = "requires root; creates loop and device-mapper devices and runs real scrubs"]
fn a_claimant_killed_as_it_claims_costs_at_most_one_pause() {
    assert!(is_root(), "must run as root");
    let tag = "claimkill";
    let mut r = start_running(tag);
    let backup = start_backup(&r.rig, &r.site, Backup::ClaimOnly);
    wait_for(std::time::Duration::from_secs(30), "the claim", || {
        r.rig.dir.join("claimed").exists()
    });
    backup.signal(libc::SIGKILL);
    drop(backup);
    // No dm reload here: the pass may still be scrubbing, and `dmsetup
    // suspend` freezes the filesystem, which cancels a running scrub (EINTR,
    // canceled:1) — a rig artefact, seen 2026-11-22, not the yield.
    let status = r.pass.wait_within(std::time::Duration::from_secs(1500));
    assert!(status.success(), "{status:?}\n{}", log_of(&r.rig, tag));
    assert_resumed_or_finished(&r, tag);
}

/// The end of a case where the pass may not have paused at all: finished to
/// the end with its original start, whether or not it resumed.
fn assert_resumed_or_finished(r: &Running, tag: &str) {
    let rec = r.rig.read_record();
    println!(
        "--- {tag}: pass log ---\n{}--- record ---\n{rec}",
        log_of(&r.rig, tag)
    );
    assert_eq!(
        record_u64(&rec, "finished"),
        Some(1),
        "{rec}\n{}",
        log_of(&r.rig, tag)
    );
    assert_eq!(r.rig.record_t_start(), r.t_start, "{rec}");
    assert!(r.rig.bytes_scrubbed() >= r.baseline_bytes, "{rec}");
    let attempt = r.site.attempt(&r.rig).expect("an attempt is filed");
    assert_eq!(attempt.outcome, "finished", "{attempt:?}");
    assert!(attempt.ok, "{attempt:?}");
}

/// A-F2: the claimant SIGKILLed after the pass yielded, before it took the
/// lock: the claim goes with it, and the pass resumes and finishes.
#[test]
#[ignore = "requires root; creates loop and device-mapper devices and runs real scrubs"]
fn a_claimant_killed_after_the_yield_lets_the_pass_resume() {
    assert!(is_root(), "must run as root");
    let tag = "yieldkill";
    let mut r = start_running(tag);
    let backup = start_backup(&r.rig, &r.site, Backup::ClaimOnly);
    wait_for(
        std::time::Duration::from_secs(120),
        "the pass to yield",
        || {
            r.site
                .attempt(&r.rig)
                .is_some_and(|a| a.outcome == "yielded")
        },
    );
    assert!(!run("mountpoint", &["-q", r.rig.mount_point.to_str().unwrap()]).0);
    r.rig.set_slow_delay(0);
    backup.signal(libc::SIGKILL);
    drop(backup);
    let status = r.pass.wait_within(std::time::Duration::from_secs(600));
    assert!(status.success(), "{status:?}\n{}", log_of(&r.rig, tag));
    assert_resumed_to_the_end(&r, tag);
}

/// A-F6: the pass SIGKILLed while yielded: nothing is mounted, its record
/// reads `interrupted` (health FAIL, operator Q3), and the next pass resumes
/// the same scrub to the end.
#[test]
#[ignore = "requires root; creates loop and device-mapper devices and runs real scrubs"]
fn a_pass_killed_while_yielded_reads_interrupted_and_the_next_resumes() {
    assert!(is_root(), "must run as root");
    let tag = "passkill";
    let mut r = start_running(tag);
    let mut backup = start_backup(&r.rig, &r.site, Backup::Full);
    wait_for(
        std::time::Duration::from_secs(120),
        "the backup to hold the lock",
        || r.rig.dir.join("holds").exists(),
    );
    r.pass.signal(libc::SIGKILL);
    r.pass.wait_within(std::time::Duration::from_secs(30));
    let attempt = r.site.attempt(&r.rig).expect("a record");
    assert_eq!(attempt.outcome, "yielded");
    assert_eq!(attempt.effective_outcome(), "interrupted", "{attempt:?}");
    assert!(!run("mountpoint", &["-q", r.rig.mount_point.to_str().unwrap()]).0);
    std::fs::write(r.rig.dir.join("release"), "").unwrap();
    backup.wait_within(std::time::Duration::from_secs(30));
    r.rig.set_slow_delay(0);
    let mut next = r.site.start_pass(&r.rig, "passkill-next");
    let status = next.wait_within(std::time::Duration::from_secs(600));
    assert!(
        status.success(),
        "{status:?}\n{}",
        log_of(&r.rig, "passkill-next")
    );
    assert!(log_of(&r.rig, "passkill-next").contains("Resuming interrupted scrub"));
    assert_resumed_to_the_end(&r, "passkill-next");
}

/// SIGTERM while yielded: the pass files `interrupted` with the signal,
/// leaves nothing mounted, and dies of the signal (exit contract unchanged).
#[test]
#[ignore = "requires root; creates loop and device-mapper devices and runs real scrubs"]
fn a_pass_stopped_while_yielded_files_interrupted_and_dies_of_the_signal() {
    use std::os::unix::process::ExitStatusExt;
    assert!(is_root(), "must run as root");
    let tag = "passterm";
    let mut r = start_running(tag);
    let mut backup = start_backup(&r.rig, &r.site, Backup::Full);
    wait_for(
        std::time::Duration::from_secs(120),
        "the backup to hold the lock",
        || r.rig.dir.join("holds").exists(),
    );
    r.pass.signal(libc::SIGTERM);
    let status = r.pass.wait_within(std::time::Duration::from_secs(30));
    assert_eq!(
        status.signal(),
        Some(libc::SIGTERM),
        "{status:?}\n{}",
        log_of(&r.rig, tag)
    );
    let attempt = r.site.attempt(&r.rig).expect("a record");
    assert_eq!(attempt.outcome, "interrupted", "{attempt:?}");
    assert_eq!(attempt.signal.as_deref(), Some("SIGTERM"));
    assert!(!attempt.ok);
    assert!(!run("mountpoint", &["-q", r.rig.mount_point.to_str().unwrap()]).0);
    std::fs::write(r.rig.dir.join("release"), "").unwrap();
    backup.wait_within(std::time::Duration::from_secs(30));
}

/// A-F4/A-F5 the way a unit stop kills a cgroup: the pass and its btrfs
/// child SIGKILLed mid-scrub, the target left mounted, the lock freed. The
/// next pass takes the leftover down, mounts afresh and resumes to the end.
#[test]
#[ignore = "requires root; creates loop and device-mapper devices and runs real scrubs"]
fn a_pass_killed_with_its_child_leaves_a_mount_the_next_pass_takes_down() {
    assert!(is_root(), "must run as root");
    let tag = "cgroupkill";
    let mut r = start_running(tag);
    let (_, kids) = run("pgrep", &["-P", &r.pass.pid().to_string()]);
    r.pass.signal(libc::SIGKILL);
    for kid in kids.split_whitespace() {
        let _ = run("kill", &["-KILL", kid]);
    }
    r.pass.wait_within(std::time::Duration::from_secs(30));
    assert!(r.rig.wait_mount_idle(std::time::Duration::from_secs(60)));
    assert!(
        run("mountpoint", &["-q", r.rig.mount_point.to_str().unwrap()]).0,
        "the killed pass left its mount"
    );
    let attempt = r.site.attempt(&r.rig).expect("a record");
    assert_eq!(attempt.effective_outcome(), "interrupted", "{attempt:?}");
    r.rig.set_slow_delay(0);
    let mut next = r.site.start_pass(&r.rig, "cgroupkill-next");
    let status = next.wait_within(std::time::Duration::from_secs(600));
    let log = log_of(&r.rig, "cgroupkill-next");
    assert!(status.success(), "{status:?}\n{log}");
    assert!(log.contains("left mounted by an earlier job"), "{log}");
    assert_resumed_to_the_end(&r, "cgroupkill-next");
}

/// A second claim during the resumed segment: the pass stops a running
/// `btrfs scrub resume -B` the same way (SIGTERM leaves it resumable there
/// too), yields again (`yields` 2), and still resumes to the end with the
/// original start.
#[test]
#[ignore = "requires root; creates loop and device-mapper devices and runs real scrubs"]
fn a_resumed_segment_yields_again_and_still_finishes() {
    assert!(is_root(), "must run as root");
    let tag = "twice";
    let mut r = start_running(tag);
    let mut first = start_backup(&r.rig, &r.site, Backup::Full);
    wait_for(
        std::time::Duration::from_secs(120),
        "the first backup to hold the lock",
        || r.rig.dir.join("holds").exists(),
    );
    let bytes_at_first = r.rig.bytes_scrubbed();
    std::fs::write(r.rig.dir.join("release"), "").unwrap();
    first.wait_within(std::time::Duration::from_secs(30));
    // Back to scrubbing: a resumed segment, under way and past the first stop.
    wait_for(
        std::time::Duration::from_secs(180),
        "the resumed segment to scrub on",
        || {
            assert!(r.pass.running(), "the pass ended: {}", log_of(&r.rig, tag));
            let rec = r.rig.read_record();
            r.site
                .attempt(&r.rig)
                .is_some_and(|a| a.outcome == "running")
                && record_u64(&rec, "t_resumed").unwrap_or(0) > 0
                && record_u64(&rec, "finished") == Some(0)
                && record_u64(&rec, "data_bytes_scrubbed").unwrap_or(0)
                    > bytes_at_first + 128 * 1024 * 1024
        },
    );
    let mut second = start_backup(&r.rig, &r.site, Backup::Full);
    wait_for(
        std::time::Duration::from_secs(120),
        "the second backup to hold the lock",
        || r.rig.dir.join("holds").exists(),
    );
    assert_eq!(
        std::fs::read_to_string(r.rig.dir.join("saw"))
            .unwrap()
            .trim(),
        "unmounted"
    );
    let attempt = r.site.attempt(&r.rig).expect("a yielded record");
    assert_eq!(attempt.outcome, "yielded", "{attempt:?}");
    assert_eq!(attempt.yields, Some(2), "{attempt:?}");
    let rec = r.rig.read_record();
    assert_eq!(
        (record_u64(&rec, "canceled"), record_u64(&rec, "finished")),
        (Some(0), Some(0)),
        "a stopped resume left a resumable record: {rec}"
    );
    r.rig.set_slow_delay(0);
    std::fs::write(r.rig.dir.join("release"), "").unwrap();
    second.wait_within(std::time::Duration::from_secs(30));
    let status = r.pass.wait_within(std::time::Duration::from_secs(600));
    assert!(status.success(), "{status:?}\n{}", log_of(&r.rig, tag));
    assert_eq!(
        log_of(&r.rig, tag)
            .matches("giving the DAS maintenance lock up to test-backup pid")
            .count(),
        2
    );
    assert_resumed_to_the_end(&r, tag);
}
