//! Small filesystem and process helpers shared by the modules that change
//! the backup configuration during a run.

use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, BufRead, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

/// Replace `path` with `contents` in one step — [`write_atomic_mode`] with
/// no mode given, so the file keeps the mode it had (and, written by root,
/// its owner and group); a new one gets the creation default.
pub fn write_atomic(path: &Path, contents: &str) -> io::Result<()> {
    write_atomic_mode(path, contents.as_bytes(), None)
}

/// Replace `path` with `contents` in one step: write a new file beside it,
/// flush it to disk, rename it over `path`, then flush the directory. A
/// reader sees the old file or the new one, never part of either — which
/// matters because `config.toml`, `btrbk.conf` and the scripts are replaced
/// while a backup run is using them. A program already reading the old file,
/// as a running bash reads its script, keeps reading it whole: the new one is
/// another inode.
///
/// Before the rename the new file is given its mode — `mode` if given, else
/// the mode of the file it replaces — and, when root writes it, the replaced
/// file's owner and group; so it never stands at `path` with any others. With
/// no mode and nothing to replace it keeps the creation default, `0o666`
/// less the umask. ACLs and other extended attributes are not carried over:
/// the new file has what its directory gives a new file.
///
/// Every call writes a temp file of its own, `.NAME.PID.N.tmp`, created only
/// under a name nothing holds: concurrent writers never touch each other's,
/// and whatever already stands beside `path` — a temp file a crash left, or
/// anything planted — is passed over, never followed, reused or removed. A
/// symlink at `path` is written through, as a plain write would be: the file
/// it names is replaced and the link kept. A link to a file that does not
/// exist fails the write — it fails closed, rather than create a file
/// wherever the link points.
///
/// A failure before the rename leaves the file at `path` untouched and no
/// temp file of this call's behind, and the error names `path`. A failure to
/// flush the directory after the rename is an error too, though the new file
/// is in place by then; it says so.
pub fn write_atomic_mode(path: &Path, contents: &[u8], mode: Option<u32>) -> io::Result<()> {
    write_atomic_with(
        path,
        contents,
        mode,
        &WriteHost {
            // SAFETY: geteuid() has no preconditions and cannot fail.
            euid: unsafe { libc::geteuid() },
            force_owner: None,
            temp_name: &unique_temp_name,
            sync_file: &|file| file.sync_all(),
            rename: &|from, to| fs::rename(from, to),
            sync_dir: &|dir| File::open(dir)?.sync_all(),
        },
    )
}

/// [`write_atomic_mode`] for a file root runs or trusts (a script, a unit, a
/// udev rule, btrbk.conf): written by root it is owned by root:root whatever
/// owned the file it replaces — one left to another user would let them
/// change what root runs (bd DAS-Backup-Manager-ztp). Written by anyone else,
/// as [`write_atomic_mode`].
pub fn write_atomic_root_owned(path: &Path, contents: &[u8], mode: Option<u32>) -> io::Result<()> {
    write_atomic_with(
        path,
        contents,
        mode,
        &WriteHost {
            // SAFETY: geteuid() has no preconditions and cannot fail.
            euid: unsafe { libc::geteuid() },
            force_owner: Some((0, 0)),
            temp_name: &unique_temp_name,
            sync_file: &|file| file.sync_all(),
            rename: &|from, to| fs::rename(from, to),
            sync_dir: &|dir| File::open(dir)?.sync_all(),
        },
    )
}

/// Make `link` a symlink to `target` in one step: the link is made under a
/// temp name of its own beside `link` ([`unique_temp_name`]; a taken name is
/// passed over, never followed or removed) and renamed over it, then the
/// directory is flushed. Whatever file or link stood at `link` is replaced
/// whole, and a reader sees the old entry or the new one. A directory there
/// fails the rename and is left. On a failed rename the temp link is removed.
pub fn replace_with_symlink(link: &Path, target: &Path) -> io::Result<()> {
    replace_with_symlink_with(link, target, &unique_temp_name)
}

/// [`replace_with_symlink`] trying the temp names `temp_name` offers.
fn replace_with_symlink_with(
    link: &Path,
    target: &Path,
    temp_name: &dyn Fn(&Path) -> PathBuf,
) -> io::Result<()> {
    let named = |e: io::Error| {
        io::Error::new(
            e.kind(),
            format!(
                "cannot link {} to {}: {e}",
                link.display(),
                target.display()
            ),
        )
    };
    let (Some(dir), Some(_)) = (link.parent(), link.file_name()) else {
        return Err(named(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path has no file name",
        )));
    };
    let mut passed_over = 0;
    let temp = loop {
        let temp = temp_name(link);
        match std::os::unix::fs::symlink(target, &temp) {
            Ok(()) => break temp,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists && passed_over < TEMP_TRIES => {
                passed_over += 1;
            }
            Err(e) => return Err(named(e)),
        }
    };
    if let Err(e) = fs::rename(&temp, link) {
        let _ = fs::remove_file(&temp);
        return Err(named(e));
    }
    File::open(dir).and_then(|d| d.sync_all()).map_err(named)
}

/// What a write asks of the system, so a test can stand in for each part.
struct WriteHost<'a> {
    /// The writer's effective user id: an owner and group are kept only by
    /// root, the one writer that can give a file away.
    euid: u32,
    /// When root writes: this owner and group, not the replaced file's
    /// ([`write_atomic_root_owned`], bd DAS-Backup-Manager-ztp).
    force_owner: Option<(u32, u32)>,
    /// The next name to try for the temp file beside the target.
    temp_name: &'a dyn Fn(&Path) -> PathBuf,
    /// Flushes the finished temp file to disk, before it is renamed: else a
    /// crash after the rename can leave an empty file at the path.
    sync_file: &'a dyn Fn(&File) -> io::Result<()>,
    /// Moves the finished temp file over the target.
    rename: &'a dyn Fn(&Path, &Path) -> io::Result<()>,
    /// Flushes the directory the target is in, so the rename lasts.
    sync_dir: &'a dyn Fn(&Path) -> io::Result<()>,
}

/// How many taken temp-file names a write passes over before it gives up.
const TEMP_TRIES: usize = 64;

/// `.NAME.PID.N.tmp` beside `target`, N counting up across the process: no
/// two calls in a process are offered one name, and no other running process
/// is offered it either.
fn unique_temp_name(target: &Path) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let mut name = OsString::from(".");
    name.push(target.file_name().unwrap_or_default());
    name.push(format!(".{}.{n}.tmp", std::process::id()));
    target.with_file_name(name)
}

/// [`write_atomic_mode`] on `host`.
fn write_atomic_with(
    path: &Path,
    contents: &[u8],
    mode: Option<u32>,
    host: &WriteHost<'_>,
) -> io::Result<()> {
    let named =
        |e: io::Error| io::Error::new(e.kind(), format!("cannot write {}: {e}", path.display()));
    let target = write_through(path).map_err(named)?;
    let (Some(dir), Some(_)) = (target.parent(), target.file_name()) else {
        return Err(named(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path has no file name",
        )));
    };
    // The file being replaced, if any. Any error but its absence fails the
    // write, though any that could arise here makes the temp file's creation
    // fail too: closed either way, never a guessed mode.
    let old = match fs::metadata(&target) {
        Ok(meta) => Some(meta),
        Err(e) => match e.kind() {
            io::ErrorKind::NotFound => None,
            _ => return Err(named(e)),
        },
    };
    let mode = mode.or(old.as_ref().map(|meta| meta.mode() & 0o7777));
    // Only root can give a file away: forced when asked, else the replaced
    // file's (bd DAS-Backup-Manager-ztp).
    let owner = match host.force_owner {
        Some(forced) if host.euid == 0 => Some(forced),
        _ => old
            .filter(|_| host.euid == 0)
            .map(|meta| (meta.uid(), meta.gid())),
    };
    let (tmp, mut file) = create_temp(&target, mode, host).map_err(named)?;
    let written = (|| {
        if let Some((uid, gid)) = owner {
            std::os::unix::fs::fchown(&file, Some(uid), Some(gid))?;
        }
        file.write_all(contents)?;
        if let Some(mode) = mode {
            // Last before the flush: `open` applied the umask, and a chown or
            // a write by anyone but root clears set-id bits.
            file.set_permissions(fs::Permissions::from_mode(mode))?;
        }
        (host.sync_file)(&file)?;
        (host.rename)(&tmp, &target)
    })();
    if let Err(e) = written {
        // Best effort, and only this call's own file: the error being
        // returned is the one that matters.
        let _ = fs::remove_file(&tmp);
        return Err(named(e));
    }
    (host.sync_dir)(dir).map_err(|e| {
        replaced_not_flushed(
            e.kind(),
            format!(
                "{} was replaced, but its directory could not be flushed to disk: {e}",
                path.display()
            ),
        )
    })
}

/// The error a write returns when the new file is already in place and only
/// the flush of its directory failed: the write happened, its durability is
/// unknown. A caller that would undo a failed write must not undo this one —
/// the other files it rolls back would then disagree with it (bd
/// DAS-Backup-Manager-akh). Tell it apart with [`was_replaced`].
#[derive(Debug)]
pub struct ReplacedNotFlushed(String);

impl std::fmt::Display for ReplacedNotFlushed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ReplacedNotFlushed {}

/// An `io::Error` of `kind` saying `message`, marked [`ReplacedNotFlushed`].
pub(crate) fn replaced_not_flushed(kind: io::ErrorKind, message: String) -> io::Error {
    io::Error::new(kind, ReplacedNotFlushed(message))
}

/// Whether `e`, or an error it wraps, says the file was replaced and only its
/// directory's flush failed.
pub fn was_replaced(e: &(dyn std::error::Error + 'static)) -> bool {
    let mut cur = Some(e);
    while let Some(err) = cur {
        if err.is::<ReplacedNotFlushed>()
            || err
                .downcast_ref::<io::Error>()
                .and_then(|io| io.get_ref())
                .is_some_and(|inner| inner.is::<ReplacedNotFlushed>())
        {
            return true;
        }
        cur = err.source();
    }
    false
}

/// Create this write's temp file under the first name `host` offers that
/// nothing holds — `create_new`, so a taken name is passed over, never
/// opened. It starts with `mode` less the umask: never wider than it ends.
fn create_temp(
    target: &Path,
    mode: Option<u32>,
    host: &WriteHost<'_>,
) -> io::Result<(PathBuf, File)> {
    for _ in 0..TEMP_TRIES {
        let tmp = (host.temp_name)(target);
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode.unwrap_or(0o666))
            .open(&tmp)
        {
            Ok(file) => return Ok((tmp, file)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        format!("no free name for a temp file beside it in {TEMP_TRIES} tries"),
    ))
}

/// Where a write to `path` lands: the file a symlink there names — which
/// must exist — or `path` itself, made absolute so its directory has a name.
fn write_through(path: &Path) -> io::Result<PathBuf> {
    if fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink()) {
        fs::canonicalize(path)
    } else {
        std::path::absolute(path)
    }
}

/// Every external command `adopt`, `expire` and the backup steps run goes
/// through this, so tests can script what `btrfs`, `findmnt`, `blkid` and
/// `btrbk` answer.
pub trait CommandRunner {
    /// Run to completion, capturing stdout and stderr.
    fn output(&self, cmd: &mut Command) -> io::Result<Output>;
    /// Run to completion, handing each line of stdout to `on_line` while the
    /// command is still writing — a backup step reports progress from btrbk's
    /// output as it goes. The `Output` carries the exit status and all of
    /// stderr; its `stdout` is empty, the lines having gone to `on_line`.
    fn stream(&self, cmd: &mut Command, on_line: &mut dyn FnMut(&str)) -> io::Result<Output>;
    /// Run `producer` and `consumer` to completion with the producer's stdout
    /// as the consumer's stdin (`btrfs send | btrfs receive`). Both stderrs
    /// are drained while they run, so neither command can block on a full
    /// pipe, and BOTH exit statuses are returned: a failed producer beside a
    /// consumer that succeeded is the caller's to tell apart. A consumer that
    /// cannot be started is an error, and the producer is stopped. A runner
    /// that cannot do this says so rather than answer for a transfer that
    /// never ran, so every other implementation is spared it.
    fn pipe(&self, producer: &mut Command, consumer: &mut Command) -> io::Result<PipeOutput> {
        let _ = (producer, consumer);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "this command runner cannot pipe one command into another",
        ))
    }
}

/// What [`CommandRunner::pipe`] read from the two commands. Each `Output`
/// carries the exit status and all of that command's stderr; the producer's
/// stdout went to the consumer, and the consumer's stdout is kept.
#[derive(Debug)]
pub struct PipeOutput {
    pub producer: Output,
    pub consumer: Output,
}

/// Read `source` to its end on its own thread.
fn drain<R: Read + Send + 'static>(mut source: R) -> std::thread::JoinHandle<io::Result<Vec<u8>>> {
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        source.read_to_end(&mut bytes).map(|_| bytes)
    })
}

fn joined(handle: std::thread::JoinHandle<io::Result<Vec<u8>>>) -> io::Result<Vec<u8>> {
    handle
        .join()
        .map_err(|_| io::Error::other("an output reader panicked"))?
}

/// The real thing.
pub struct SystemRunner;

impl CommandRunner for SystemRunner {
    fn output(&self, cmd: &mut Command) -> io::Result<Output> {
        cmd.output()
    }

    fn stream(&self, cmd: &mut Command, on_line: &mut dyn FnMut(&str)) -> io::Result<Output> {
        let mut child = cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
        // stderr MUST be drained concurrently with stdout, not after the child
        // exits. A pipe buffer is ~64 KiB on Linux; once it fills, the child
        // blocks in write(2), therefore stops producing stdout, therefore the
        // stdout loop below blocks forever on a line that never comes and
        // `wait()` is never reached. `output()` avoids this by draining both
        // streams on separate threads internally; this is the same thing, done
        // by hand because stdout is read line by line (bd DAS-Backup-Manager-az3).
        let mut stderr = child.stderr.take().expect("stderr is piped above");
        let drain = std::thread::spawn(move || {
            let mut bytes = Vec::new();
            stderr.read_to_end(&mut bytes).map(|_| bytes)
        });
        let stdout = child.stdout.take().expect("stdout is piped above");
        // A read that fails ends the loop, not the function: the child is
        // still reaped, so it never outlives the step as an orphan still
        // writing to a target. Dropping the reader closes the pipe, so a child
        // that writes again dies of SIGPIPE instead of blocking.
        let pumped = pump_lines(io::BufReader::new(stdout), on_line);
        let status = child.wait()?;
        // The drain ends at stderr's EOF, which the exit above guarantees.
        let stderr = drain
            .join()
            .map_err(|_| io::Error::other("the stderr reader panicked"))??;
        pumped?;
        Ok(Output {
            status,
            stdout: Vec::new(),
            stderr,
        })
    }

    fn pipe(&self, producer: &mut Command, consumer: &mut Command) -> io::Result<PipeOutput> {
        Self::pipe_for_real(producer, consumer)
    }
}

impl SystemRunner {
    /// [`CommandRunner::pipe`] for real.
    fn pipe_for_real(producer: &mut Command, consumer: &mut Command) -> io::Result<PipeOutput> {
        let mut first = producer
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let feed = first.stdout.take().expect("stdout is piped above");
        let started = consumer
            .stdin(Stdio::from(feed))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn();
        // The `Command` still owns the read end of the pipe. While it does,
        // a consumer that exits early leaves a producer blocked forever on a
        // full pipe instead of dying of SIGPIPE; dropping it here leaves the
        // consumer's own copy as the only one.
        consumer.stdin(Stdio::null());
        let mut second = match started {
            Ok(child) => child,
            Err(e) => {
                let _ = first.kill();
                let _ = first.wait();
                return Err(e);
            }
        };
        let first_err = drain(first.stderr.take().expect("stderr is piped above"));
        let second_out = drain(second.stdout.take().expect("stdout is piped above"));
        let second_err = drain(second.stderr.take().expect("stderr is piped above"));
        // Both are waited for whatever the first wait says: no child outlives
        // the call writing to a target.
        let second_status = second.wait();
        let first_status = first.wait();
        let (second_status, first_status) = (second_status?, first_status?);
        Ok(PipeOutput {
            producer: Output {
                status: first_status,
                stdout: Vec::new(),
                stderr: joined(first_err)?,
            },
            consumer: Output {
                status: second_status,
                stdout: joined(second_out)?,
                stderr: joined(second_err)?,
            },
        })
    }
}

/// Hand each line of `reader` to `on_line`, without its `\n` or `\r\n`, as it
/// arrives. A line that is not UTF-8 is delivered with U+FFFD in place of the
/// bad bytes: `BufRead::lines` ends the stream with an error there instead,
/// and a step that stopped reading btrbk's output while btrbk went on writing
/// to a target was reported as failed with the transfer still running.
fn pump_lines(mut reader: impl BufRead, on_line: &mut dyn FnMut(&str)) -> io::Result<()> {
    let mut line = Vec::new();
    loop {
        line.clear();
        if reader.read_until(b'\n', &mut line)? == 0 {
            return Ok(());
        }
        if line.ends_with(b"\n") {
            line.pop();
            if line.ends_with(b"\r") {
                line.pop();
            }
        }
        on_line(&String::from_utf8_lossy(&line));
    }
}

/// A scripted `CommandRunner` for tests.
#[cfg(test)]
pub(crate) mod testing {
    use super::CommandRunner;
    use std::io;
    use std::os::unix::process::ExitStatusExt;
    use std::path::Path;
    use std::process::{Command, ExitStatus, Output};
    use std::sync::Mutex;

    /// Make the file at `path` impossible to replace — for root too — while
    /// it still reads: it moves to the longest name a file can have, which
    /// leaves no room for a temp file's name beside it, and a symlink at
    /// `path` points there. (`setup`'s installer tests, in the binary crate,
    /// carry a copy.)
    pub(crate) fn unreplaceable(path: &Path) {
        let real = path.with_file_name("x".repeat(255));
        std::fs::rename(path, &real).unwrap();
        std::os::unix::fs::symlink(&real, path).unwrap();
    }

    /// Answers by the command's full argv, joined with single spaces. An
    /// unscripted command exits 1 with no output, so a test cannot pass by
    /// accident on a call it never expected. `stream` answers the same way,
    /// handing the scripted stdout to its callback line by line.
    pub(crate) struct Scripted {
        answers: Vec<(String, i32, String)>,
        /// What a command writes to stderr, by argv; none when unlisted.
        stderr: Vec<(String, String)>,
        /// Paths whose `btrfs subvolume delete` really removes the directory.
        deletable: Vec<String>,
        /// Whether an unscripted `btrfs subvolume snapshot [-r] <src> <dst>`
        /// really makes the directory `<dst>` and exits 0.
        snapshotting: bool,
        /// Command-line fragments of the snapshots that fail.
        failing: Vec<String>,
        /// Piped pairs by `<producer argv> | <consumer argv>`: the two exit
        /// codes, and a directory the consumer makes when it exits 0 (what
        /// `btrfs receive` leaves behind).
        pipes: Vec<(String, i32, i32, Option<String>)>,
        /// Whether an argv scripted more than once answers with each entry in
        /// turn (the last one repeating), where it otherwise always answers
        /// with the first.
        sequenced: bool,
        calls: Mutex<Vec<String>>,
    }

    fn argv_of(cmd: &Command) -> String {
        std::iter::once(cmd.get_program())
            .chain(cmd.get_args())
            .map(|a| a.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(" ")
    }

    impl Scripted {
        pub(crate) fn new(answers: &[(&str, i32, &str)]) -> Self {
            Self::from_owned(
                answers
                    .iter()
                    .map(|(k, c, o)| (k.to_string(), *c, o.to_string()))
                    .collect(),
            )
        }

        pub(crate) fn from_owned(answers: Vec<(String, i32, String)>) -> Self {
            Self {
                answers,
                stderr: Vec::new(),
                deletable: Vec::new(),
                snapshotting: false,
                failing: Vec::new(),
                pipes: Vec::new(),
                sequenced: false,
                calls: Mutex::new(Vec::new()),
            }
        }

        /// The same runner, where every `btrfs subvolume snapshot [-r] <src>
        /// <dst>` that is not scripted makes the directory `<dst>` and exits 0,
        /// so a test can follow a sequence of snapshots on a real directory.
        pub(crate) fn snapshotting(mut self) -> Self {
            self.snapshotting = true;
            self
        }

        /// The same runner, where a snapshot whose command line contains
        /// `fragment` fails (exit 1) even when snapshots are being made.
        pub(crate) fn failing_snapshots_of(mut self, fragment: &str) -> Self {
            self.failing.push(fragment.to_string());
            self
        }

        /// The same runner, where an argv scripted several times answers with
        /// each entry in turn, the last repeating: a listing read before and
        /// after a step says different things.
        pub(crate) fn sequenced(mut self) -> Self {
            self.sequenced = true;
            self
        }

        /// The same runner, where piping `producer` into `consumer` (each an
        /// argv, joined with single spaces) exits with the two codes and, when
        /// the consumer exits 0, makes the directory `creates`. An unscripted
        /// pipe exits 1 on both sides. The call is recorded as
        /// `<producer> | <consumer>`.
        pub(crate) fn piping(
            mut self,
            (producer, consumer): (&str, &str),
            (producer_code, consumer_code): (i32, i32),
            creates: Option<&str>,
        ) -> Self {
            self.pipes.push((
                format!("{producer} | {consumer}"),
                producer_code,
                consumer_code,
                creates.map(str::to_string),
            ));
            self
        }

        /// The same runner, with `argv` also writing `text` to stderr.
        pub(crate) fn with_stderr(mut self, argv: &str, text: &str) -> Self {
            self.stderr.push((argv.to_string(), text.to_string()));
            self
        }

        /// The same runner, where `btrfs subvolume delete <path>` for each
        /// listed path really removes that directory and exits 0.
        pub(crate) fn deleting_too(mut self, paths: Vec<String>) -> Self {
            self.deletable.extend(paths);
            self
        }

        /// A runner where `btrfs subvolume delete <path>` for each listed path
        /// removes that directory and exits 0, so a test can assert on what
        /// remains. Every other command is unscripted (exit 1).
        pub(crate) fn deleting(paths: Vec<String>) -> Self {
            Self {
                deletable: paths,
                ..Self::from_owned(Vec::new())
            }
        }

        /// Every argv run so far, in order.
        pub(crate) fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl CommandRunner for Scripted {
        fn output(&self, cmd: &mut Command) -> io::Result<Output> {
            let argv = std::iter::once(cmd.get_program())
                .chain(cmd.get_args())
                .map(|a| a.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join(" ");
            self.calls.lock().unwrap().push(argv.clone());
            if let Some(path) = argv
                .strip_prefix("btrfs subvolume delete ")
                .filter(|p| self.deletable.iter().any(|d| d == p))
            {
                std::fs::remove_dir_all(path)?;
                return Ok(Output {
                    status: ExitStatus::from_raw(0),
                    stdout: Vec::new(),
                    stderr: Vec::new(),
                });
            }
            let nth = if self.sequenced {
                // This call is already recorded: the ones before it are the
                // entries of the same argv it has used up.
                self.calls
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|c| **c == argv)
                    .count()
                    - 1
            } else {
                0
            };
            let matching: Vec<&(String, i32, String)> =
                self.answers.iter().filter(|(k, _, _)| *k == argv).collect();
            let scripted = matching
                .get(nth.min(matching.len().saturating_sub(1)))
                .copied();
            if scripted.is_none()
                && self.snapshotting
                && let Some(args) = argv.strip_prefix("btrfs subvolume snapshot ")
                && !self.failing.iter().any(|f| argv.contains(f.as_str()))
                && let Some(dst) = args.rsplit(' ').next()
            {
                std::fs::create_dir(dst)?;
                return Ok(Output {
                    status: ExitStatus::from_raw(0),
                    stdout: Vec::new(),
                    stderr: Vec::new(),
                });
            }
            let (code, stdout) = scripted
                .map(|(_, c, o)| (*c, o.clone()))
                .unwrap_or((1, String::new()));
            let stderr = self
                .stderr
                .iter()
                .find(|(k, _)| *k == argv)
                .map(|(_, e)| e.clone().into_bytes())
                .unwrap_or_default();
            Ok(Output {
                status: ExitStatus::from_raw(code << 8),
                stdout: stdout.into_bytes(),
                stderr,
            })
        }

        fn pipe(
            &self,
            producer: &mut Command,
            consumer: &mut Command,
        ) -> io::Result<super::PipeOutput> {
            let key = format!("{} | {}", argv_of(producer), argv_of(consumer));
            self.calls.lock().unwrap().push(key.clone());
            let (pc, cc, creates) = self
                .pipes
                .iter()
                .find(|(k, ..)| *k == key)
                .map(|(_, p, c, d)| (*p, *c, d.clone()))
                .unwrap_or((1, 1, None));
            if cc == 0
                && let Some(dir) = creates
            {
                std::fs::create_dir(dir)?;
            }
            let done = |code: i32| Output {
                status: ExitStatus::from_raw(code << 8),
                stdout: Vec::new(),
                stderr: Vec::new(),
            };
            Ok(super::PipeOutput {
                producer: done(pc),
                consumer: done(cc),
            })
        }

        fn stream(&self, cmd: &mut Command, on_line: &mut dyn FnMut(&str)) -> io::Result<Output> {
            let out = self.output(cmd)?;
            for line in String::from_utf8_lossy(&out.stdout).lines() {
                on_line(line);
            }
            Ok(Output {
                stdout: Vec::new(),
                ..out
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_runner_captures_output_and_exit_status() {
        let out = SystemRunner
            .output(std::process::Command::new("sh").args(["-c", "printf hi; exit 3"]))
            .unwrap();
        assert_eq!(out.stdout, b"hi");
        assert_eq!(out.status.code(), Some(3));
        assert!(
            SystemRunner
                .output(&mut std::process::Command::new(
                    "/nonexistent/das-no-such-binary"
                ))
                .is_err()
        );
    }

    #[test]
    fn system_runner_streams_stdout_lines_and_keeps_the_status_and_stderr() {
        let mut lines = Vec::new();
        let out = SystemRunner
            .stream(
                Command::new("sh").args(["-c", "echo one; echo two >&2; echo three; exit 4"]),
                &mut |line| lines.push(line.to_string()),
            )
            .unwrap();
        assert_eq!(lines, ["one", "three"]);
        assert_eq!(out.status.code(), Some(4));
        assert_eq!(out.stderr, b"two\n");
        assert!(out.stdout.is_empty(), "stdout went to the callback");
        // A program that cannot be started is an error, never an empty success.
        assert!(
            SystemRunner
                .stream(
                    &mut Command::new("/nonexistent/das-no-such-binary"),
                    &mut |_| {}
                )
                .is_err()
        );
    }

    /// Each line reaches the callback while the command still runs: the
    /// child writes `ready`, then waits (up to 5 s) for a file only the
    /// callback creates. Read after the exit, the child would time out.
    #[test]
    fn system_runner_hands_over_each_line_while_the_command_runs() {
        let dir = tempfile::tempdir().unwrap();
        let flag = dir.path().join("seen");
        let script = format!(
            "echo ready; for i in $(seq 50); do [ -e '{}' ] && {{ echo done; exit 0; }}; \
             sleep 0.1; done; echo timeout",
            flag.display()
        );
        let mut lines = Vec::new();
        let out = SystemRunner
            .stream(Command::new("sh").args(["-c", &script]), &mut |line| {
                if line == "ready" {
                    fs::write(&flag, b"").unwrap();
                }
                lines.push(line.to_string());
            })
            .unwrap();
        assert_eq!(lines, ["ready", "done"]);
        assert!(out.status.success());
    }

    #[test]
    fn system_runner_pipes_one_command_into_another_and_returns_both_statuses() {
        let out = SystemRunner
            .pipe(
                Command::new("sh").args(["-c", "printf hello; echo p >&2; exit 5"]),
                Command::new("sh").args(["-c", "cat >&2; echo c >&2; exit 0"]),
            )
            .unwrap();
        // A failed producer beside a consumer that succeeded stays visible.
        assert_eq!(out.producer.status.code(), Some(5));
        assert_eq!(out.consumer.status.code(), Some(0));
        assert_eq!(out.producer.stderr, b"p\n");
        // What the producer wrote reached the consumer's stdin.
        assert_eq!(out.consumer.stderr, b"helloc\n");
        let out = SystemRunner
            .pipe(
                Command::new("sh").args(["-c", "printf x"]),
                Command::new("sh").args(["-c", "cat >/dev/null; exit 3"]),
            )
            .unwrap();
        assert!(out.producer.status.success());
        assert_eq!(out.consumer.status.code(), Some(3));
    }

    /// A consumer that exits without reading (a `btrfs receive` that refuses
    /// at once) must end the producer: the parent must not keep the pipe's
    /// read end open, or a producer with more than a pipe buffer to write
    /// blocks forever with the run's locks held. Bounded so a regression
    /// fails, not hangs.
    #[test]
    fn a_consumer_that_exits_unread_ends_the_producer_instead_of_hanging() {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let out = SystemRunner.pipe(
                Command::new("sh").args(["-c", "head -c 4194304 /dev/zero"]),
                Command::new("sh").args(["-c", "exit 1"]),
            );
            let _ = tx.send(out);
        });
        match rx.recv_timeout(std::time::Duration::from_secs(20)) {
            Ok(Ok(out)) => {
                assert_eq!(out.consumer.status.code(), Some(1));
                assert!(
                    !out.producer.status.success(),
                    "the producer died of SIGPIPE, which is not a success"
                );
            }
            Ok(Err(e)) => panic!("pipe failed: {e}"),
            Err(_) => panic!("the producer hung on a consumer that never read"),
        }
    }

    #[test]
    fn pipe_drains_both_stderrs_past_a_pipe_buffer() {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let big = "head -c 204800 /dev/zero | tr '\\0' 'x' >&2";
            let out = SystemRunner.pipe(
                Command::new("sh").args(["-c", &format!("{big}; echo data")]),
                Command::new("sh").args(["-c", &format!("{big}; cat >/dev/null")]),
            );
            let _ = tx.send(out.map(|o| (o.producer.stderr.len(), o.consumer.stderr.len())));
        });
        match rx.recv_timeout(std::time::Duration::from_secs(20)) {
            Ok(Ok((p, c))) => assert_eq!((p, c), (204_800, 204_800)),
            Ok(Err(e)) => panic!("pipe failed: {e}"),
            Err(_) => panic!("pipe deadlocked on a large stderr write"),
        }
    }

    #[test]
    fn a_consumer_that_cannot_start_stops_the_producer_and_is_an_error() {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let out = SystemRunner.pipe(
                Command::new("sh").args(["-c", "sleep 30"]),
                &mut Command::new("/nonexistent/das-no-such-binary"),
            );
            let _ = tx.send(out.is_err());
        });
        assert_eq!(
            rx.recv_timeout(std::time::Duration::from_secs(20)),
            Ok(true),
            "an unstartable consumer is an error, and the producer is not left running"
        );
    }

    #[test]
    fn a_runner_that_cannot_pipe_refuses_instead_of_answering() {
        struct NoPipe;
        impl CommandRunner for NoPipe {
            fn output(&self, cmd: &mut Command) -> io::Result<Output> {
                cmd.output()
            }
            fn stream(&self, _: &mut Command, _: &mut dyn FnMut(&str)) -> io::Result<Output> {
                Err(io::Error::other("unused"))
            }
        }
        let err = NoPipe
            .pipe(&mut Command::new("true"), &mut Command::new("true"))
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Unsupported);
    }

    /// More stderr than a pipe holds (~64 KiB) used to deadlock the reader:
    /// the child blocked writing stderr and stopped writing stdout (bd
    /// DAS-Backup-Manager-az3). Bounded so a regression fails, not hangs.
    #[test]
    fn system_runner_streams_past_more_stderr_than_a_pipe_buffer() {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut lines = Vec::new();
            let out = SystemRunner.stream(
                Command::new("sh").args([
                    "-c",
                    "echo start; head -c 204800 /dev/zero | tr '\\0' 'x' >&2; echo done",
                ]),
                &mut |line| lines.push(line.to_string()),
            );
            let _ = tx.send(out.map(|o| (lines, o.stderr.len())));
        });
        match rx.recv_timeout(std::time::Duration::from_secs(20)) {
            Ok(Ok((lines, stderr_len))) => {
                assert_eq!(lines, ["start", "done"]);
                assert_eq!(stderr_len, 204_800, "all of stderr is kept");
            }
            Ok(Err(e)) => panic!("stream failed: {e}"),
            Err(_) => panic!("stream deadlocked on a large stderr write"),
        }
    }

    /// btrbk prints subvolume paths, and a path is not always UTF-8. The
    /// line is delivered with U+FFFD for the bad byte and the stream goes on
    /// to the next line and to the exit status.
    #[test]
    fn system_runner_streams_a_line_that_is_not_utf8_and_goes_on() {
        let mut lines = Vec::new();
        let out = SystemRunner
            .stream(
                Command::new("sh").args(["-c", "printf 'a\\377b\\nnext\\n'; exit 2"]),
                &mut |line| lines.push(line.to_string()),
            )
            .unwrap();
        assert_eq!(lines, ["a\u{fffd}b", "next"]);
        assert_eq!(out.status.code(), Some(2));
    }

    #[test]
    fn pump_lines_strips_line_endings_and_keeps_a_last_line_without_one() {
        let mut lines = Vec::new();
        pump_lines(
            io::Cursor::new(&b"one\r\ntwo\n\nthree\rfour\r\nlast"[..]),
            &mut |l| lines.push(l.to_string()),
        )
        .unwrap();
        // A lone \r is part of a line; only \r\n and \n end one. A final line
        // needs no ending. An empty line is still a line.
        assert_eq!(lines, ["one", "two", "", "three\rfour", "last"]);
        // A final \r with no \n after it is kept: only the pair is an ending.
        let mut lines = Vec::new();
        pump_lines(io::Cursor::new(&b"a\r"[..]), &mut |l| {
            lines.push(l.to_string())
        })
        .unwrap();
        assert_eq!(lines, ["a\r"]);
        // No input is no line.
        let mut lines = Vec::new();
        pump_lines(io::Cursor::new(&b""[..]), &mut |l| {
            lines.push(l.to_string())
        })
        .unwrap();
        assert!(lines.is_empty());
    }

    /// A read that fails after some lines are delivered: those lines were
    /// handed over, the half line was not, and the failure is returned, not
    /// swallowed into an empty success.
    #[test]
    fn pump_lines_returns_a_read_error_after_the_lines_before_it() {
        struct FailsAfter(Option<&'static [u8]>);
        impl Read for FailsAfter {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                match self.0.take() {
                    Some(data) => {
                        buf[..data.len()].copy_from_slice(data);
                        Ok(data.len())
                    }
                    None => Err(io::Error::other("disk on fire")),
                }
            }
        }
        let mut lines = Vec::new();
        let err = pump_lines(
            io::BufReader::new(FailsAfter(Some(b"one\ntwo"))),
            &mut |l| lines.push(l.to_string()),
        )
        .unwrap_err();
        assert_eq!(lines, ["one"]);
        assert!(err.to_string().contains("disk on fire"), "{err}");
    }

    #[test]
    fn scripted_streams_its_stdout_and_answers_with_status_and_stderr() {
        let runner = testing::Scripted::new(&[("btrbk run", 10, "a\nb\n")])
            .with_stderr("btrbk run", "ERROR: x\n");
        let mut lines = Vec::new();
        let out = runner
            .stream(Command::new("btrbk").arg("run"), &mut |l| {
                lines.push(l.to_string())
            })
            .unwrap();
        assert_eq!(lines, ["a", "b"]);
        assert_eq!(out.status.code(), Some(10));
        assert_eq!(out.stderr, b"ERROR: x\n");
        assert!(out.stdout.is_empty());
        assert_eq!(runner.calls(), ["btrbk run"]);
    }

    // bd DAS-Backup-Manager-6wt fix rounds 4 and 5 — every write replaces
    // the file whole with a new file of its own, which has the old one's
    // mode (and, as root, its owner and group) before it is renamed into
    // place; writers never touch each other's temp files; a failure names
    // the path and leaves the old file.

    use std::io::Read;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicUsize};

    fn inode(path: &Path) -> u64 {
        fs::metadata(path).unwrap().ino()
    }

    fn mode_of(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o7777
    }

    /// This process's umask, as the kernel reports it. Read, never set: tests
    /// run on threads that share it.
    fn umask() -> u32 {
        let status = fs::read_to_string("/proc/self/status").unwrap();
        let field = status
            .lines()
            .find_map(|l| l.strip_prefix("Umask:"))
            .expect("Umask: in /proc/self/status");
        u32::from_str_radix(field.trim(), 8).unwrap()
    }

    /// Every name in `dir`, sorted.
    fn names_in(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    fn real_rename(from: &Path, to: &Path) -> io::Result<()> {
        fs::rename(from, to)
    }

    fn real_sync_dir(dir: &Path) -> io::Result<()> {
        File::open(dir)?.sync_all()
    }

    /// Only the flush after the rename is "replaced": a write that failed
    /// before it is not (bd DAS-Backup-Manager-akh).
    #[test]
    fn only_a_failed_directory_flush_reads_as_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "old").unwrap();
        let no_flush = |_: &Path| Err(io::Error::other("EIO"));
        let err = write_atomic_with(
            &path,
            b"new",
            None,
            &host(&unique_temp_name, &real_rename, &no_flush),
        )
        .unwrap_err();
        assert_eq!(fs::read(&path).unwrap(), b"new");
        assert!(was_replaced(&err), "{err}");
        let boxed: Box<dyn std::error::Error> = Box::new(err);
        assert!(was_replaced(&*boxed));

        let no_rename = |_: &Path, _: &Path| Err(io::Error::other("EXDEV"));
        let err = write_atomic_with(
            &path,
            b"newer",
            None,
            &host(&unique_temp_name, &no_rename, &real_sync_dir),
        )
        .unwrap_err();
        assert_eq!(fs::read(&path).unwrap(), b"new");
        assert!(!was_replaced(&err), "{err}");
    }

    /// Root installing a file root will run or trust forces its owner:
    /// a script someone chowned to another user must not stay theirs (bd
    /// DAS-Backup-Manager-ztp). Simulated with ids this process may give.
    #[test]
    fn a_forced_owner_replaces_the_old_files_owner_when_root_writes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("backup-run.sh");
        fs::write(&path, "old").unwrap();
        let old = fs::metadata(&path).unwrap();
        // Forced to a group the file does not start in and a new file would
        // not get either: only the chown can put it there.
        let forced_gid = another_group();
        assert_ne!(old.gid(), forced_gid, "fixture must start in another group");
        let forced = WriteHost {
            euid: 0,
            force_owner: Some((old.uid(), forced_gid)),
            ..host(&unique_temp_name, &real_rename, &real_sync_dir)
        };
        write_atomic_with(&path, b"new", Some(0o755), &forced).unwrap();
        let meta = fs::metadata(&path).unwrap();
        assert_eq!((meta.uid(), meta.gid()), (old.uid(), forced_gid));
        assert_eq!(meta.mode() & 0o7777, 0o755);
    }

    /// The new file is flushed to disk before it is renamed over the old one
    /// (bd DAS-Backup-Manager-9df, H3).
    #[test]
    fn the_temp_file_is_flushed_before_the_rename() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "old").unwrap();
        let steps = Mutex::new(Vec::new());
        let sync = |file: &File| {
            steps.lock().unwrap().push("sync");
            file.sync_all()
        };
        let rename = |from: &Path, to: &Path| {
            steps.lock().unwrap().push("rename");
            fs::rename(from, to)
        };
        let traced = WriteHost {
            sync_file: &sync,
            ..host(&unique_temp_name, &rename, &real_sync_dir)
        };
        write_atomic_with(&path, b"new", None, &traced).unwrap();
        assert_eq!(*steps.lock().unwrap(), ["sync", "rename"]);
        assert_eq!(fs::read(&path).unwrap(), b"new");
    }

    /// A temp file is created no wider than the file it becomes: a 0600
    /// config.toml is never world-readable while it is written (9df, H4).
    #[test]
    fn a_temp_file_starts_no_wider_than_its_final_mode() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("config.toml");
        let real = host(&unique_temp_name, &real_rename, &real_sync_dir);
        let (tmp, _file) = create_temp(&target, Some(0o600), &real).unwrap();
        assert_eq!(mode_of(&tmp) & !0o600, 0, "{:o}", mode_of(&tmp));
    }

    /// Temp names carry the writer's pid, so two processes are never offered
    /// one name (9df, H5).
    #[test]
    fn a_temp_name_carries_the_pid() {
        let name = unique_temp_name(Path::new("/etc/das-backup/config.toml"));
        let name = name.file_name().unwrap().to_str().unwrap();
        assert!(
            name.starts_with(&format!(".config.toml.{}.", std::process::id())),
            "{name}"
        );
        assert!(name.ends_with(".tmp"), "{name}");
    }

    fn real_euid() -> u32 {
        // SAFETY: geteuid() has no preconditions and cannot fail.
        unsafe { libc::geteuid() }
    }

    /// The real host, but for the parts a test names.
    fn host<'a>(
        temp_name: &'a dyn Fn(&Path) -> PathBuf,
        rename: &'a dyn Fn(&Path, &Path) -> io::Result<()>,
        sync_dir: &'a dyn Fn(&Path) -> io::Result<()>,
    ) -> WriteHost<'a> {
        WriteHost {
            euid: real_euid(),
            force_owner: None,
            temp_name,
            sync_file: &|file| file.sync_all(),
            rename,
            sync_dir,
        }
    }

    /// Offers `names` as temp-file names, in order, and panics if asked for
    /// one more: a test knows exactly which names a write tried.
    fn scripted_names(names: Vec<PathBuf>) -> impl Fn(&Path) -> PathBuf {
        let names = Mutex::new(names.into_iter());
        move |_| {
            names
                .lock()
                .unwrap()
                .next()
                .expect("asked for more temp-file names than scripted")
        }
    }

    /// A group this process may give a file of its own: any, as root; else
    /// one it is a member of besides its own.
    fn another_group() -> u32 {
        if real_euid() == 0 {
            return 4243;
        }
        // SAFETY: getegid() has no preconditions; getgroups() writes at most
        // `len` gids into a buffer that holds `len`.
        let egid = unsafe { libc::getegid() };
        let len = unsafe { libc::getgroups(0, std::ptr::null_mut()) };
        let mut groups = vec![0 as libc::gid_t; usize::try_from(len).unwrap()];
        let got = unsafe { libc::getgroups(len, groups.as_mut_ptr()) };
        groups.truncate(usize::try_from(got).expect("getgroups"));
        groups
            .into_iter()
            .find(|g| *g != egid)
            .expect("this test needs root, or a user in a second group")
    }

    /// Give `path` an owner and group a write would not give its own new
    /// file: uid 4242 and gid 4243 as root; else this user and a second group
    /// it is in. Returns them.
    fn give_away(path: &Path) -> (u32, u32) {
        let (uid, gid) = if real_euid() == 0 {
            (4242, 4243)
        } else {
            (real_euid(), another_group())
        };
        std::os::unix::fs::chown(path, Some(uid), Some(gid)).unwrap();
        (uid, gid)
    }

    #[test]
    fn write_atomic_refuses_when_the_directory_is_missing_and_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("absent/file.txt");
        let err = write_atomic(&path, "x").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound, "{err}");
        assert!(!path.exists());
        assert!(names_in(dir.path()).is_empty());
    }

    #[test]
    fn a_name_with_no_room_for_a_temp_file_beside_it_fails_and_keeps_the_old_file() {
        // The longest name a file can have: every temp-file name made from it
        // is longer, so the write fails before anything is made — for root
        // too.
        let dir = tempfile::tempdir().unwrap();
        let name = "x".repeat(255);
        let path = dir.path().join(&name);
        fs::write(&path, "old").unwrap();
        let err = write_atomic(&path, "new").unwrap_err();
        assert!(
            err.to_string()
                .starts_with(&format!("cannot write {}: ", path.display())),
            "{err}"
        );
        assert_eq!(fs::read(&path).unwrap(), b"old");
        assert_eq!(names_in(dir.path()), [name]);
    }

    #[test]
    fn a_reader_of_the_old_file_reads_it_whole_and_a_new_open_reads_the_new_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("backup-run.sh");
        // Larger than any read buffer, so the reader is part-way in, as a
        // running bash is.
        let old: Vec<u8> = (0..20_000u32)
            .flat_map(|i| format!("# old line {i}\n").into_bytes())
            .collect();
        fs::write(&path, &old).unwrap();
        let before = inode(&path);
        let mut reader = File::open(&path).unwrap();
        let mut first = vec![0u8; 4096];
        reader.read_exact(&mut first).unwrap();

        write_atomic_mode(&path, b"#!/bin/bash\nnew\n", Some(0o755)).unwrap();

        let mut rest = Vec::new();
        reader.read_to_end(&mut rest).unwrap();
        assert_eq!(
            [first, rest].concat(),
            old,
            "a file already open is the old one, whole"
        );
        assert_eq!(fs::read(&path).unwrap(), b"#!/bin/bash\nnew\n");
        assert_ne!(inode(&path), before, "a new file, renamed into place");
    }

    #[test]
    fn a_temp_file_that_cannot_be_made_fails_the_write_with_its_own_error_and_names_the_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("das-backup.service");
        fs::write(&path, "old unit").unwrap();
        // The one name offered lies in a directory that does not exist.
        let names = scripted_names(vec![dir.path().join("gone/.das-backup.service.tmp")]);
        let err = write_atomic_with(
            &path,
            b"new unit",
            None,
            &host(&names, &real_rename, &real_sync_dir),
        )
        .unwrap_err();
        assert!(
            err.to_string()
                .starts_with(&format!("cannot write {}: ", path.display())),
            "{err}"
        );
        assert_eq!(
            err.kind(),
            io::ErrorKind::NotFound,
            "the error is what stood in the way: {err}"
        );
        assert_eq!(fs::read(&path).unwrap(), b"old unit");
        assert_eq!(names_in(dir.path()), ["das-backup.service"]);

        // A directory that cannot be written: as root it can, so only then.
        if real_euid() != 0 {
            let ro = dir.path().join("ro");
            fs::create_dir(&ro).unwrap();
            let file = ro.join("btrbk.conf");
            fs::write(&file, "old conf").unwrap();
            fs::set_permissions(&ro, fs::Permissions::from_mode(0o555)).unwrap();
            let err = write_atomic_mode(&file, b"new conf", None).unwrap_err();
            fs::set_permissions(&ro, fs::Permissions::from_mode(0o755)).unwrap();
            assert!(
                err.to_string()
                    .starts_with(&format!("cannot write {}: ", file.display())),
                "{err}"
            );
            assert_eq!(fs::read(&file).unwrap(), b"old conf");
            assert_eq!(names_in(&ro), ["btrbk.conf"], "no temp file left");
        }
    }

    #[test]
    fn a_write_that_fails_at_the_rename_removes_its_own_temp_file_and_keeps_the_old_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("das-backup.timer");
        fs::write(&path, "old").unwrap();
        let refuse = |_: &Path, _: &Path| -> io::Result<()> {
            Err(io::Error::new(io::ErrorKind::PermissionDenied, "refused"))
        };
        let err = write_atomic_with(
            &path,
            b"new",
            Some(0o644),
            &host(&unique_temp_name, &refuse, &real_sync_dir),
        )
        .unwrap_err();
        assert!(
            err.to_string()
                .starts_with(&format!("cannot write {}: ", path.display())),
            "{err}"
        );
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied, "{err}");
        assert_eq!(fs::read(&path).unwrap(), b"old");
        assert_eq!(
            names_in(dir.path()),
            ["das-backup.timer"],
            "its temp file is gone"
        );

        // Through the real rename: a directory at the path.
        let unit = dir.path().join("das-backup.service");
        fs::create_dir(&unit).unwrap();
        fs::write(unit.join("inside"), "kept").unwrap();
        let err = write_atomic_mode(&unit, b"new", Some(0o644)).unwrap_err();
        assert!(
            err.to_string()
                .starts_with(&format!("cannot write {}: ", unit.display())),
            "{err}"
        );
        assert_eq!(fs::read(unit.join("inside")).unwrap(), b"kept");
        assert_eq!(
            names_in(dir.path()),
            ["das-backup.service", "das-backup.timer"]
        );
    }

    #[test]
    fn the_file_gets_exactly_the_mode_it_is_given() {
        let dir = tempfile::tempdir().unwrap();
        // 0o664 and 0o666 carry bits a umask of 022 strips: only an
        // explicit chmod after the open leaves them on.
        for mode in [0o755, 0o750, 0o644, 0o600, 0o664, 0o666] {
            let path = dir.path().join(format!("given-{mode:o}"));
            // Over an existing file of another mode: a given mode wins.
            fs::write(&path, "old").unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
            write_atomic_mode(&path, b"x", Some(mode)).unwrap();
            assert_eq!(mode_of(&path), mode, "{mode:o}");
        }
    }

    #[test]
    fn with_no_mode_given_the_new_file_has_the_old_ones_or_the_creation_default() {
        let dir = tempfile::tempdir().unwrap();
        // The reviewer's case first: a private file stays private. Then bits
        // a umask strips, and set-id bits, which a write or a chown clears.
        for mode in [0o600, 0o640, 0o664, 0o666, 0o755, 0o4755, 0o2750] {
            let path = dir.path().join(format!("kept-{mode:o}"));
            fs::write(&path, "old").unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
            write_atomic(&path, "new").unwrap();
            assert_eq!(mode_of(&path), mode, "{mode:o}");
            assert_eq!(fs::read(&path).unwrap(), b"new");
        }
        let path = dir.path().join("new");
        write_atomic(&path, "x").unwrap();
        assert_eq!(mode_of(&path), 0o666 & !umask(), "a new file: the default");
    }

    #[test]
    fn the_new_file_has_its_mode_owner_and_group_before_it_is_renamed_into_place() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "old").unwrap();
        let (uid, gid) = give_away(&path);
        // A set-user-id bit: a chown clears it, so a chown made after the
        // chmod would leave the file without it.
        fs::set_permissions(&path, fs::Permissions::from_mode(0o4750)).unwrap();
        let seen = Mutex::new(None);
        let watch = |from: &Path, to: &Path| -> io::Result<()> {
            let meta = fs::metadata(from)?;
            *seen.lock().unwrap() = Some((
                meta.mode() & 0o7777,
                meta.uid(),
                meta.gid(),
                fs::read(from)?,
                fs::read(to)?,
            ));
            fs::rename(from, to)
        };
        let as_root = WriteHost {
            euid: 0,
            force_owner: None,
            temp_name: &unique_temp_name,
            sync_file: &|file| file.sync_all(),
            rename: &watch,
            sync_dir: &real_sync_dir,
        };
        write_atomic_with(&path, b"new", None, &as_root).unwrap();
        let (mode, u, g, temp, at_path) = seen.into_inner().unwrap().expect("renamed");
        assert_eq!(mode, 0o4750, "the old file's mode, before the rename");
        assert_eq!((u, g), (uid, gid), "and its owner and group");
        assert_eq!(temp, b"new", "the new file is complete");
        assert_eq!(
            at_path, b"old",
            "while the old one still stands at the path"
        );
        assert_eq!(mode_of(&path), 0o4750);
        assert_eq!(fs::read(&path).unwrap(), b"new");

        // Not root: the mode is kept; the owner and group are the writer's.
        let other = dir.path().join("btrbk.conf");
        fs::write(&other, "old").unwrap();
        give_away(&other);
        fs::set_permissions(&other, fs::Permissions::from_mode(0o640)).unwrap();
        let not_root = WriteHost {
            euid: 4242,
            ..host(&unique_temp_name, &real_rename, &real_sync_dir)
        };
        write_atomic_with(&other, b"new", None, &not_root).unwrap();
        let meta = fs::metadata(&other).unwrap();
        // SAFETY: getegid() has no preconditions and cannot fail.
        let egid = unsafe { libc::getegid() };
        assert_eq!(meta.mode() & 0o7777, 0o640);
        assert_eq!((meta.uid(), meta.gid()), (real_euid(), egid));
    }

    #[test]
    fn the_owner_and_group_are_kept_as_root_and_only_as_root() {
        // Through the real host: whoever runs this test.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "old").unwrap();
        let (uid, gid) = give_away(&path);
        write_atomic(&path, "new").unwrap();
        let meta = fs::metadata(&path).unwrap();
        // SAFETY: getegid() has no preconditions and cannot fail.
        let egid = unsafe { libc::getegid() };
        let expected = if real_euid() == 0 {
            (uid, gid)
        } else {
            (real_euid(), egid)
        };
        assert_eq!((meta.uid(), meta.gid()), expected);
    }

    #[test]
    fn a_taken_temp_name_is_passed_over_and_whatever_holds_it_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("das-backup.timer");
        fs::write(&path, "old").unwrap();
        let victim = dir.path().join("victim");
        fs::write(&victim, "precious").unwrap();
        // Another writer's temp file, a link planted to a file worth keeping,
        // and a directory: each name is taken.
        let theirs = dir.path().join(".das-backup.timer.1.0.tmp");
        fs::write(&theirs, "another writer's").unwrap();
        let link = dir.path().join(".das-backup.timer.1.1.tmp");
        std::os::unix::fs::symlink(&victim, &link).unwrap();
        let sub = dir.path().join(".das-backup.timer.1.2.tmp");
        fs::create_dir(&sub).unwrap();
        let free = dir.path().join(".das-backup.timer.1.3.tmp");
        let before = inode(&theirs);
        let names = scripted_names(vec![
            theirs.clone(),
            link.clone(),
            sub.clone(),
            free.clone(),
        ]);

        write_atomic_with(
            &path,
            b"new",
            None,
            &host(&names, &real_rename, &real_sync_dir),
        )
        .unwrap();

        assert_eq!(fs::read(&path).unwrap(), b"new");
        assert_eq!(
            fs::read(&theirs).unwrap(),
            b"another writer's",
            "never truncated, written or removed"
        );
        assert_eq!(inode(&theirs), before);
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read(&victim).unwrap(), b"precious", "never followed");
        assert!(sub.is_dir());
        assert!(
            !free.exists(),
            "the name it took is now the file at the path"
        );
        assert_eq!(
            names_in(dir.path()),
            [
                ".das-backup.timer.1.0.tmp",
                ".das-backup.timer.1.1.tmp",
                ".das-backup.timer.1.2.tmp",
                "das-backup.timer",
                "victim"
            ]
        );
    }

    #[test]
    fn a_write_gives_up_after_so_many_taken_names_and_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("btrbk.conf");
        fs::write(&path, "old").unwrap();
        let taken: Vec<PathBuf> = (0..TEMP_TRIES)
            .map(|i| dir.path().join(format!(".btrbk.conf.1.{i}.tmp")))
            .collect();
        for name in &taken {
            fs::write(name, "taken").unwrap();
        }
        // One short of the limit: the last name it may try is free.
        let mut offered = taken[..TEMP_TRIES - 1].to_vec();
        offered.push(dir.path().join(".btrbk.conf.2.0.tmp"));
        let names = scripted_names(offered);
        write_atomic_with(
            &path,
            b"new",
            None,
            &host(&names, &real_rename, &real_sync_dir),
        )
        .unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"new");

        // At the limit: every name it may try is taken.
        let names = scripted_names(taken.clone());
        let err = write_atomic_with(
            &path,
            b"newer",
            None,
            &host(&names, &real_rename, &real_sync_dir),
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists, "{err}");
        assert!(
            err.to_string()
                .starts_with(&format!("cannot write {}: ", path.display())),
            "{err}"
        );
        assert_eq!(fs::read(&path).unwrap(), b"new");
        for name in &taken {
            assert_eq!(fs::read(name).unwrap(), b"taken", "{}", name.display());
        }
    }

    #[test]
    fn the_directory_is_flushed_after_the_rename_and_a_failure_to_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "old").unwrap();
        let flushed = Mutex::new(Vec::new());
        let refuse = |d: &Path| -> io::Result<()> {
            flushed
                .lock()
                .unwrap()
                .push((d.to_path_buf(), fs::read(&path)?));
            Err(io::Error::new(io::ErrorKind::PermissionDenied, "refused"))
        };
        let err = write_atomic_with(
            &path,
            b"new",
            None,
            &host(&unique_temp_name, &real_rename, &refuse),
        )
        .unwrap_err();
        assert_eq!(
            *flushed.lock().unwrap(),
            [(dir.path().to_path_buf(), b"new".to_vec())],
            "its own directory, once, after the rename"
        );
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied, "{err}");
        assert!(
            err.to_string()
                .starts_with(&format!("{} was replaced, but ", path.display())),
            "{err}"
        );
        assert_eq!(fs::read(&path).unwrap(), b"new");
        assert_eq!(names_in(dir.path()), ["config.toml"]);
    }

    #[test]
    fn a_symlink_at_the_path_is_written_through_and_stays_a_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("btrbk.conf");
        fs::write(&real, "old").unwrap();
        fs::set_permissions(&real, fs::Permissions::from_mode(0o600)).unwrap();
        let link = dir.path().join("link.conf");
        std::os::unix::fs::symlink(&real, &link).unwrap();

        write_atomic_mode(&link, b"new", None).unwrap();

        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink(),
            "the link is kept: one real file, as a plain write leaves it"
        );
        assert_eq!(fs::read(&real).unwrap(), b"new");
        assert_eq!(mode_of(&real), 0o600, "the file it names keeps its mode");
    }

    #[test]
    fn a_symlink_that_names_nothing_fails_the_write_and_nothing_is_made() {
        let dir = tempfile::tempdir().unwrap();
        // One into a directory that is not there; one to a file that is not
        // there, in one that is — a plain write would create that file.
        let into_nothing = dir.path().join("btrbk.conf");
        std::os::unix::fs::symlink(dir.path().join("gone/btrbk.conf"), &into_nothing).unwrap();
        let to_nothing = dir.path().join("config.toml");
        std::os::unix::fs::symlink(dir.path().join("absent.toml"), &to_nothing).unwrap();
        for link in [&into_nothing, &to_nothing] {
            let err = write_atomic(link, "new").unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::NotFound, "{err}");
            assert!(
                err.to_string()
                    .starts_with(&format!("cannot write {}: ", link.display())),
                "{err}"
            );
        }
        assert_eq!(
            names_in(dir.path()),
            ["btrbk.conf", "config.toml"],
            "nothing made, both links kept"
        );
    }

    #[test]
    fn concurrent_writers_each_replace_the_file_whole_and_a_reader_never_sees_part_of_one() {
        // The reviewer's shape: writers replacing one file, a reader checking
        // each read is one whole version.
        const WRITERS: usize = 4;
        const VERSIONS: usize = 100;
        const BODY: usize = 1 << 18;
        /// Version `v` of writer `w`: one byte repeated, then a trailer
        /// naming both.
        fn version(w: usize, v: usize) -> Vec<u8> {
            let mut text = vec![b'a' + u8::try_from(w).unwrap(); BODY];
            text.extend_from_slice(format!("\nEND {w} {v:03}\n").as_bytes());
            text
        }
        /// The writer and version `read` is, if it is one whole version.
        fn whole(read: &[u8]) -> Option<(usize, usize)> {
            let trailer = std::str::from_utf8(read.get(BODY..)?).ok()?;
            let (w, v) = trailer
                .strip_prefix("\nEND ")?
                .strip_suffix('\n')?
                .split_once(' ')?;
            let (w, v): (usize, usize) = (w.parse().ok()?, v.parse().ok()?);
            (w <= WRITERS && v <= VERSIONS && read == version(w, v)).then_some((w, v))
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, version(WRITERS, 0)).unwrap();
        let done = AtomicBool::new(false);
        let (reads, torn) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let errors = Mutex::new(Vec::new());
        std::thread::scope(|s| {
            s.spawn(|| {
                while !done.load(Ordering::SeqCst) {
                    match fs::read(&path) {
                        Ok(read) => {
                            reads.fetch_add(1, Ordering::SeqCst);
                            if whole(&read).is_none() {
                                torn.fetch_add(1, Ordering::SeqCst);
                            }
                        }
                        Err(e) => errors.lock().unwrap().push(format!("read: {e}")),
                    }
                }
            });
            let writers: Vec<_> = (0..WRITERS)
                .map(|w| {
                    let (path, errors) = (&path, &errors);
                    s.spawn(move || {
                        for v in 1..=VERSIONS {
                            if let Err(e) = write_atomic_mode(path, &version(w, v), None) {
                                errors.lock().unwrap().push(format!("write {w} {v}: {e}"));
                            }
                        }
                    })
                })
                .collect();
            for writer in writers {
                writer.join().unwrap();
            }
            done.store(true, Ordering::SeqCst);
        });
        let (reads, torn) = (reads.into_inner(), torn.into_inner());
        let errors = errors.into_inner().unwrap();
        // Shown with --nocapture: how much the reader saw.
        eprintln!(
            "{reads} reads during {} writes; {torn} torn; {} writes failed",
            WRITERS * VERSIONS,
            errors.len()
        );
        assert!(
            errors.is_empty() && torn == 0,
            "{} of {} writes failed, as {:?}; {torn} of {reads} reads were not one whole version",
            errors.len(),
            WRITERS * VERSIONS,
            &errors[..errors.len().min(2)]
        );
        let last = whole(&fs::read(&path).unwrap()).expect("the file ends whole");
        assert_eq!(
            last.1, VERSIONS,
            "and is one writer's last version: {last:?}"
        );
        assert_eq!(
            names_in(dir.path()),
            ["config.toml"],
            "no temp file left behind"
        );
    }

    /// bd DAS-Backup-Manager-5237.14: a taken temp name is passed over, never
    /// followed or removed, [`TEMP_TRIES`] times and no more.
    #[test]
    fn a_symlink_passes_over_taken_temp_names_up_to_the_limit() {
        for (taken, works) in [(TEMP_TRIES, true), (TEMP_TRIES + 1, false)] {
            let dir = tempfile::tempdir().unwrap();
            let link = dir.path().join("link");
            for n in 0..taken {
                fs::write(dir.path().join(format!("t{n}")), "theirs").unwrap();
            }
            let next = std::cell::Cell::new(0);
            let done = replace_with_symlink_with(&link, Path::new("/dev/null"), &|link| {
                let n = next.get();
                next.set(n + 1);
                link.with_file_name(format!("t{n}"))
            });
            match done {
                Ok(()) => {
                    assert!(works, "{taken} taken names");
                    assert_eq!(fs::read_link(&link).unwrap(), Path::new("/dev/null"));
                }
                Err(e) => {
                    assert!(!works, "{taken} taken names: {e}");
                    assert_eq!(e.kind(), io::ErrorKind::AlreadyExists);
                    assert!(fs::symlink_metadata(&link).is_err());
                }
            }
            for n in 0..taken {
                let kept = fs::read_to_string(dir.path().join(format!("t{n}"))).unwrap();
                assert_eq!(kept, "theirs");
            }
        }
    }
}
