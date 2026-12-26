//! Deleting snapshots from backup targets.
//!
//! Backs two commands that differ only in how they SELECT snapshots:
//!
//! * `btrdasd forget <glob>` (`bd DAS-Backup-Manager-u8n`) — selects by series
//!   name. For snapshots stranded under a name no config entry holds: the old
//!   `snapshot_name` matches no retention rule, so btrbk never prunes them
//!   (`btrbk clean` handles incomplete/garbled only, `btrbk prune` matches
//!   configured names) and they accumulate forever. A series whose entry sync
//!   retired is not one of them: its backups are `btrdasd subvol expire`'s to
//!   remove once past their window, and `forget` refuses it
//!   ([`protected_series`], bd DAS-Backup-Manager-ow2a).
//! * `btrdasd purge <glob>` (`bd DAS-Backup-Manager-rt6`) — selects by file
//!   path, via the index, then deletes every snapshot containing it.
//!
//! # Why purge is snapshot-granular, and always will be
//!
//! Removing a file from inside a backup is not a missing feature, it is
//! impossible. Target snapshots are received read-only subvolumes; deleting a
//! file requires clearing `ro`, which permanently destroys the Received UUID
//! that only `btrfs receive` can set. Per `.claude/rules/backup.md` that leaves
//! "a subvolume that looks like a valid replica while its content may drift",
//! and silently disqualifies it as an incremental parent. Mutating an
//! already-sent LOCAL parent is equally unsafe: `btrfs send -p` diffs against it
//! and never re-emits what the target is missing.
//!
//! So the only sound removal is the whole snapshot, and the cost — losing those
//! restore points, and a full re-send afterwards — is stated up front rather
//! than discovered.
//!
//! # Every copy, and what the index keeps
//!
//! One snapshot has a copy on each target it was sent to, and one on the
//! source until btrbk prunes it. [`delete_copies`] goes through all of them
//! (bd DAS-Backup-Manager-eg4j.27): a copy it could not reach or delete keeps
//! its index record, so running the command again finds it. The source copy
//! matters to `purge` for a second reason: btrbk sends every source snapshot a
//! target lacks, so one left behind would put the content back.

use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};

use serde::Serialize;

use crate::btrbk_conf::{normalise_dir, resolve_snapshot_names, source_subdir, source_targets};
use crate::config::{Config, Source};
use crate::db::{Database, Snapshot};
use crate::doctor::glob_match;
use crate::expire::longest_window_days;
use crate::fsutil::CommandRunner;
use crate::reconcile::{VerifiedRoots, kept_longest, root_for};

/// Why a plan refused to run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ForgetRefusal {
    /// The pattern matches a series btrbk is still backing up, or a retired or
    /// top-level one whose backups are kept ([`protected_series`]).
    LiveSeries(String),
    /// The pattern matched nothing.
    NoMatch,
}

/// One snapshot selected for deletion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForgetCandidate {
    pub id: i64,
    pub series: String,
    pub ts: String,
    /// The directory under a target the series is received into.
    pub source: String,
    pub path: PathBuf,
}

impl ForgetCandidate {
    /// The snapshot's directory name, the same on every side: `<series>.<ts>`.
    pub fn dirname(&self) -> String {
        format!("{}.{}", self.series, self.ts)
    }
}

/// What a forget/purge would delete, before anything is touched.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ForgetPlan {
    pub candidates: Vec<ForgetCandidate>,
    /// Distinct series the candidates belong to, for the summary.
    pub series: BTreeSet<String>,
}

impl ForgetPlan {
    pub fn is_empty(&self) -> bool {
        self.candidates.is_empty()
    }
}

/// Snapshot names btrbk is currently configured to produce.
///
/// Read from the generated `btrbk.conf` rather than re-derived from
/// `config.toml`: that file is what btrbk actually reads, so it cannot disagree
/// with reality the way a second implementation of the naming rules could.
///
/// The state series' `btrbk-state.conf` beside it (`after_index` entries,
/// bd 9eq9) is read too: its names are as live as the main file's, and
/// `forget` must not take them. That file is optional; one that exists and
/// cannot be read is an error like the main one.
pub fn live_snapshot_names(btrbk_conf: &Path) -> std::io::Result<Vec<String>> {
    let mut names = parse_live_snapshot_names(&std::fs::read_to_string(btrbk_conf)?);
    if let Some(text) = read_state_conf(btrbk_conf)? {
        names.extend(parse_live_snapshot_names(&text));
    }
    Ok(names)
}

/// The text of the state conf beside `btrbk_conf`, `None` when there is none.
fn read_state_conf(btrbk_conf: &Path) -> std::io::Result<Option<String>> {
    match std::fs::read_to_string(btrbk_conf.with_file_name("btrbk-state.conf")) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Pure half of [`live_snapshot_names`].
pub fn parse_live_snapshot_names(conf: &str) -> Vec<String> {
    conf.lines()
        .map(str::trim)
        .filter_map(|line| line.strip_prefix("snapshot_name"))
        .map(|rest| rest.trim().to_string())
        .filter(|n| !n.is_empty())
        .collect()
}

/// Map each `subvolume` declared in `btrbk.conf` to the `snapshot_name` btrbk
/// will actually write for it.
///
/// Same rationale as [`live_snapshot_names`], and the same source of truth: the
/// generated file btrbk itself consumes. Re-deriving the mapping from
/// `config.toml` would reintroduce the second-implementation drift that
/// `DAS-Backup-Manager-5ig` was — `resolve_snapshot_names` disambiguates a bare
/// `@` to `root-` when another subvolume also resolves to `root`, and nothing
/// outside that function can predict when that happens.
pub fn live_subvol_snapshot_names(
    btrbk_conf: &Path,
) -> std::io::Result<std::collections::HashMap<String, String>> {
    let mut map = parse_subvol_snapshot_names(&std::fs::read_to_string(btrbk_conf)?);
    if let Some(text) = read_state_conf(btrbk_conf)? {
        map.extend(parse_subvol_snapshot_names(&text));
    }
    Ok(map)
}

/// Pure half of [`live_subvol_snapshot_names`].
///
/// btrbk.conf nests `snapshot_name` under the `subvolume` it belongs to:
///
/// ```text
/// subvolume             @
///   snapshot_name       root-
/// ```
///
/// A `subvolume` with no `snapshot_name` of its own is absent from the map
/// rather than guessed at — callers must treat "not present" as "do not act",
/// never as "use a default".
pub fn parse_subvol_snapshot_names(conf: &str) -> std::collections::HashMap<String, String> {
    let mut map = std::collections::HashMap::new();
    let mut current: Option<String> = None;
    for line in conf.lines().map(str::trim) {
        if let Some(rest) = line.strip_prefix("subvolume") {
            let name = rest.trim();
            current = (!name.is_empty()).then(|| name.to_string());
        } else if let Some(rest) = line.strip_prefix("snapshot_name") {
            let value = rest.trim();
            if let Some(subvol) = current.as_ref()
                && !value.is_empty()
            {
                map.insert(subvol.clone(), value.to_string());
            }
        } else if line.starts_with("volume ") {
            // A new volume block ends the previous subvolume's scope.
            current = None;
        }
    }
    map
}

/// The series `forget` must never take: those btrbk still writes (`live`,
/// read from `btrbk.conf`), and the series of every retired entry in
/// `sources` — a retired entry is rendered out of `btrbk.conf`, but its
/// backups are kept until `subvol expire` judges them past their window, and
/// the report says so (bd DAS-Backup-Manager-ow2a). A top level (`.`) is
/// never expired at all. Named as expiry names them
/// ([`crate::btrbk_conf::resolve_snapshot_names`] over each source's
/// entries), so the two cannot disagree on which series is whose.
pub fn protected_series(live: &[String], sources: &[crate::config::Source]) -> Vec<String> {
    let mut names = live.to_vec();
    for source in sources {
        let resolved = crate::btrbk_conf::resolve_snapshot_names(&source.subvolumes);
        for (entry, name) in source.subvolumes.iter().zip(resolved) {
            if entry.retired.is_some() || entry.name == crate::adopt::TOP_LEVEL {
                names.push(name);
            }
        }
    }
    names
}

/// Select snapshots whose SERIES NAME matches `pattern`.
///
/// Refuses outright if the pattern also matches a series btrbk still writes —
/// the guard that stops `ClaudeCodeProjects-claude-cowork*` from taking the live
/// `...-desktop-maintenance` chain along with the stranded `...-linux` one.
pub fn plan_forget(
    snapshots: &[Snapshot],
    pattern: &str,
    live_names: &[String],
) -> Result<ForgetPlan, ForgetRefusal> {
    if let Some(hit) = live_names.iter().find(|n| glob_match(pattern, n)) {
        return Err(ForgetRefusal::LiveSeries(hit.clone()));
    }
    let plan = collect(snapshots.iter().filter(|s| glob_match(pattern, &s.name)));
    if plan.is_empty() {
        return Err(ForgetRefusal::NoMatch);
    }
    Ok(plan)
}

/// Select snapshots by id, for purge — which resolves ids through the index
/// rather than by name.
///
/// The live-series guard does NOT apply here and must not: purging a leaked
/// credential means removing it from the series that is still being backed up.
/// That is the whole point, and it is why purge states the re-send cost up front.
pub fn plan_purge(snapshots: &[Snapshot], ids: &[i64]) -> Result<ForgetPlan, ForgetRefusal> {
    let wanted: BTreeSet<i64> = ids.iter().copied().collect();
    let plan = collect(snapshots.iter().filter(|s| wanted.contains(&s.id)));
    if plan.is_empty() {
        return Err(ForgetRefusal::NoMatch);
    }
    Ok(plan)
}

fn collect<'a>(it: impl Iterator<Item = &'a Snapshot>) -> ForgetPlan {
    let mut plan = ForgetPlan::default();
    for snap in it {
        plan.series.insert(snap.name.clone());
        plan.candidates.push(ForgetCandidate {
            id: snap.id,
            series: snap.name.clone(),
            ts: snap.ts.clone(),
            source: snap.source.clone(),
            path: PathBuf::from(&snap.path),
        });
    }
    plan
}

/// What became of one copy of a snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "result", content = "detail", rename_all = "snake_case")]
pub enum CopyResult {
    /// Dry run: it is there and would be deleted.
    WouldDelete,
    Deleted,
    /// The index named it on a target that was looked at; it is not there.
    AlreadyGone,
    /// Not deleted because it could not be reached or is not certainly this
    /// snapshot; the reason.
    Skipped(String),
    /// The deletion was tried and failed; the reason.
    Failed(String),
    /// Left on purpose (`forget` never deletes on the source); the reason.
    Kept(String),
}

impl CopyResult {
    /// The copy is, or may be, still there although it was to be deleted.
    fn left_behind(&self) -> bool {
        matches!(self, Self::Skipped(_) | Self::Failed(_))
    }

    fn off_disk(&self) -> bool {
        matches!(self, Self::Deleted | Self::AlreadyGone)
    }
}

/// One copy of a selected snapshot, on a target or on the source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SnapshotCopy {
    #[serde(skip)]
    pub snapshot_id: i64,
    /// `<series>.<timestamp>`.
    pub snapshot: String,
    /// `target <label>` or `source <label>`.
    pub place: String,
    pub path: PathBuf,
    #[serde(skip)]
    pub on_source: bool,
    #[serde(flatten)]
    pub result: CopyResult,
}

/// What [`delete_copies`] did, or in a dry run would do.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeletionOutcome {
    pub copies: Vec<SnapshotCopy>,
    /// The index could not be brought in step with the deletions.
    pub index_errors: Vec<String>,
    /// What the next backup of each affected live series will cost.
    pub resend: Vec<String>,
    /// Each configured target that could not be looked at, where the index
    /// records no copy of some snapshot: nothing says whether one is there.
    pub not_looked_at: Vec<String>,
}

impl DeletionOutcome {
    /// Every copy that was to go is gone, and the index says so.
    pub fn complete(&self) -> bool {
        self.index_errors.is_empty() && self.left_behind() == 0
    }

    pub fn left_behind(&self) -> usize {
        self.count(CopyResult::left_behind)
    }

    pub fn count(&self, want: impl Fn(&CopyResult) -> bool) -> usize {
        self.copies.iter().filter(|c| want(&c.result)).count()
    }
}

/// What [`delete_copies`] works on. The caller holds the maintenance lock and
/// has mounted what it could; nothing is mounted here.
pub struct DeletionJob<'a> {
    pub config: &'a Config,
    pub database: &'a Database,
    /// The target roots shown to be the configured filesystems' top levels.
    pub verified: &'a VerifiedRoots,
    pub is_mountpoint: &'a dyn Fn(&Path) -> bool,
    pub runner: &'a dyn CommandRunner,
    /// `purge` deletes the source copy too; `forget` only names it.
    pub delete_on_source: bool,
    pub dry_run: bool,
}

/// Delete every copy of every snapshot in `plan`, then bring the index in
/// step: a snapshot leaves it only when no copy is left behind.
pub fn delete_copies(
    job: &DeletionJob<'_>,
    plan: &ForgetPlan,
) -> rusqlite::Result<DeletionOutcome> {
    // Every copy is known before the first one is deleted: an index that
    // cannot be read stops the command with nothing touched.
    let mut copies = Vec::new();
    for c in &plan.candidates {
        let (on_source, judged) = source_copies(job, c)?;
        copies.extend(on_source);
        copies.extend(target_copies(job, c, &judged)?);
    }
    if !job.dry_run {
        for copy in &mut copies {
            if copy.result == CopyResult::WouldDelete {
                let spawned = job.runner.output(&mut delete_command(&copy.path));
                copy.result = match delete_outcome(spawned) {
                    Ok(()) => CopyResult::Deleted,
                    Err(e) => CopyResult::Failed(e),
                };
            }
        }
    }
    let index_errors = if job.dry_run {
        Vec::new()
    } else {
        update_index(job, plan, &copies)
    };
    let resend = if job.delete_on_source {
        resend_notes(job, plan, &copies)
    } else {
        Vec::new()
    };
    let not_looked_at = targets_not_looked_at(job, plan, &copies);
    Ok(DeletionOutcome {
        copies,
        index_errors,
        resend,
        not_looked_at,
    })
}

/// Why the configured target at `root` cannot be looked at, `None` when it can.
fn unreadable_target(job: &DeletionJob<'_>, root: &str) -> Option<String> {
    if job.verified.roots.iter().any(|r| r == root) {
        return None;
    }
    let refused = job.verified.refused.iter().find(|(m, _)| m == root);
    Some(refused.map_or_else(
        || "the target is not mounted".into(),
        |(_, why)| why.clone(),
    ))
}

/// The targets that could not be looked at, unless each snapshot has a copy
/// reported there already. No copy is recorded, so this holds nothing up; but
/// the index may lack one (a walk that failed, a rebuild without that target).
fn targets_not_looked_at(
    job: &DeletionJob<'_>,
    plan: &ForgetPlan,
    copies: &[SnapshotCopy],
) -> Vec<String> {
    let mut notes = Vec::new();
    for target in &job.config.targets {
        let Some(why) = unreadable_target(job, &target.mount) else {
            continue;
        };
        let place = format!("target {}", target.label);
        let unrecorded = plan
            .candidates
            .iter()
            .filter(|c| {
                !copies
                    .iter()
                    .any(|x| x.snapshot_id == c.id && x.place == place)
            })
            .count();
        if unrecorded > 0 {
            notes.push(format!(
                "{place}: {why}; the index records no copy there of {unrecorded} of the {} \
                 snapshot(s)",
                plan.candidates.len()
            ));
        }
    }
    notes
}

/// Whether `name` is one plain path component.
pub(crate) fn one_component(name: &str) -> bool {
    let mut parts = Path::new(name).components();
    matches!(parts.next(), Some(Component::Normal(p)) if p == name) && parts.next().is_none()
}

/// Look at `dir/<dirname>`: `WouldDelete` when it is a real directory in a
/// real directory. Only a name that is certainly absent is `AlreadyGone`; a
/// link, a file, or a path that cannot be read is skipped.
pub(crate) fn look(dir: &Path, dirname: &str) -> CopyResult {
    for path in [dir.to_path_buf(), dir.join(dirname)] {
        match std::fs::symlink_metadata(&path) {
            Ok(m) if m.is_dir() => {}
            Ok(_) => {
                return CopyResult::Skipped(format!("{} is not a directory", path.display()));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return CopyResult::AlreadyGone,
            Err(e) => {
                return CopyResult::Skipped(format!("{} cannot be read: {e}", path.display()));
            }
        }
    }
    CopyResult::WouldDelete
}

/// The copies of `c` on the targets: every path the index records, and the
/// place it would have on each target that can be looked at, so a copy the
/// index never recorded goes as well. The paths in `judged` are left out:
/// [`source_copies`] answered for them. No other recorded path is dropped.
fn target_copies(
    job: &DeletionJob<'_>,
    c: &ForgetCandidate,
    judged: &[PathBuf],
) -> rusqlite::Result<Vec<SnapshotCopy>> {
    let dirname = c.dirname();
    let mut copies: Vec<SnapshotCopy> = Vec::new();
    let mut recorded = vec![c.path.clone()];
    recorded.extend(
        job.database
            .targets_for_snapshot(c.id)?
            .into_iter()
            .map(|(_, path)| PathBuf::from(path)),
    );
    if one_component(&c.source) && one_component(&dirname) {
        recorded.extend(
            job.verified
                .roots
                .iter()
                .map(|root| Path::new(root).join(&c.source).join(&dirname))
                .filter(|path| path.symlink_metadata().is_ok()),
        );
    }
    // A row whose targets are done is named by its source copy (`update_index`).
    for path in recorded.into_iter().filter(|p| !judged.contains(p)) {
        if copies.iter().any(|x| x.path == path) {
            continue;
        }
        let (place, result) = judge_target_path(job, c, &path);
        copies.push(SnapshotCopy {
            snapshot_id: c.id,
            snapshot: dirname.clone(),
            place,
            path,
            on_source: false,
            result,
        });
    }
    Ok(copies)
}

/// Where a recorded path is and what may be done with it. It is a string from
/// the index about to be handed to `btrfs subvolume delete` as root, so it
/// must be exactly `<verified root>/<source>/<series>.<timestamp>` of its own
/// row: nothing else on a target, a recovery drive's `@` least of all, can be
/// reached from here.
fn judge_target_path(
    job: &DeletionJob<'_>,
    c: &ForgetCandidate,
    path: &Path,
) -> (String, CopyResult) {
    let text = path.to_string_lossy();
    let configured: Vec<String> = job.config.targets.iter().map(|t| t.mount.clone()).collect();
    let Some(root) = root_for(&text, &configured) else {
        return (
            "no configured target".into(),
            CopyResult::Skipped(
                "no configured target is mounted there; for a mount path no longer in use, \
                 `btrdasd reconcile --forget-root` drops its records"
                    .into(),
            ),
        );
    };
    let place = job
        .config
        .targets
        .iter()
        .find(|t| t.mount == root)
        .map_or_else(|| root.to_string(), |t| format!("target {}", t.label));
    if let Some(why) = unreadable_target(job, root) {
        return (place, CopyResult::Skipped(why));
    }
    let dirname = c.dirname();
    let dir = Path::new(root).join(&c.source);
    if !one_component(&c.source) || !one_component(&dirname) || path != dir.join(&dirname) {
        return (
            place,
            CopyResult::Skipped("not the path this snapshot is received at".into()),
        );
    }
    let result = look(&dir, &dirname);
    (place, result)
}

fn lists_series(source: &Source, series: &str) -> bool {
    resolve_snapshot_names(&source.subvolumes)
        .iter()
        .any(|n| n == series)
}

/// The copies of `c` on the source side, found through the config (the index
/// does not cover them), and every path judged here, present or not.
///
/// Only a source that sends the series to the snapshot's own directory says
/// for certain that the snapshot of that name is this one; from no other is
/// anything deleted. When no source does, its label, `target_subdirs` or
/// entries changed since the snapshot was indexed, and the copy may be with
/// any of them: each is looked at and what it holds is reported, unless the
/// index has a snapshot of its own for it. So is the source copy the row
/// itself is named by (bd DAS-Backup-Manager-eg4j.28).
fn source_copies(
    job: &DeletionJob<'_>,
    c: &ForgetCandidate,
) -> rusqlite::Result<(Vec<SnapshotCopy>, Vec<PathBuf>)> {
    let dirname = c.dirname();
    let mut copies: Vec<SnapshotCopy> = Vec::new();
    let mut judged: Vec<PathBuf> = Vec::new();
    if !one_component(&dirname) {
        return Ok((copies, judged));
    }
    let sends_here = |s: &Source| normalise_dir(source_subdir(s)) == normalise_dir(&c.source);
    let certain = |s: &Source| sends_here(s) && lists_series(s, &c.series);
    let any_certain = job.config.sources.iter().any(certain);
    // Certain ones first: of two sources with one directory, theirs counts.
    let mut sources: Vec<&Source> = job.config.sources.iter().collect();
    sources.sort_by_key(|s| !certain(s));
    for source in sources {
        let dir = Path::new(&source.volume).join(&source.snapshot_dir);
        let path = dir.join(&dirname);
        if judged.contains(&path) {
            continue;
        }
        if !certain(source) && path != c.path {
            if any_certain {
                continue;
            }
            let subdir = normalise_dir(source_subdir(source));
            let own_row = job
                .database
                .snapshot_id_by_key(&subdir, &c.series, &c.ts)?
                .is_some_and(|id| id != c.id);
            if own_row && !sends_here(source) {
                continue;
            }
        }
        judged.push(path.clone());
        let found = if (job.is_mountpoint)(Path::new(&source.volume)) {
            look(&dir, &dirname)
        } else {
            CopyResult::Skipped(format!(
                "the source volume {} is not mounted",
                source.volume
            ))
        };
        let result = match found {
            // The index claimed nothing here, so there is nothing to say.
            CopyResult::AlreadyGone => continue,
            CopyResult::WouldDelete if !job.delete_on_source => {
                CopyResult::Kept("forget deletes on the targets only".into())
            }
            CopyResult::WouldDelete if !sends_here(source) => CopyResult::Skipped(format!(
                "source {} sends to {} now, not to {}: check it and delete it by hand",
                source.label,
                source_subdir(source),
                c.source
            )),
            CopyResult::WouldDelete if !certain(source) => CopyResult::Skipped(format!(
                "source {} has no entry for this series: check it and delete it by hand",
                source.label
            )),
            CopyResult::Skipped(why) if !job.delete_on_source => CopyResult::Kept(why),
            other => other,
        };
        copies.push(SnapshotCopy {
            snapshot_id: c.id,
            snapshot: dirname.clone(),
            place: format!("source {}", source.label),
            path,
            on_source: true,
            result,
        });
    }
    Ok((copies, judged))
}

/// Prune the snapshots with no copy left behind; for the others drop only the
/// records of the copies that went, and name the row by the copy that keeps it
/// findable longest: one at its place on a configured target (of several, the
/// one [`kept_longest`] takes, as reconcile does), else the source
/// copy (reconcile drops that row only once no copy is left anywhere,
/// [`crate::reconcile::plan`]), else whatever is left. A
/// path under a retired mount comes last: `reconcile --forget-root` drops the
/// rows named by one, with every other record they have.
fn update_index(job: &DeletionJob<'_>, plan: &ForgetPlan, copies: &[SnapshotCopy]) -> Vec<String> {
    let mut errors = Vec::new();
    let mut doomed = Vec::new();
    for c in &plan.candidates {
        let own: Vec<&SnapshotCopy> = copies.iter().filter(|x| x.snapshot_id == c.id).collect();
        if !own.iter().any(|x| x.result.left_behind()) {
            doomed.push(c.id);
            continue;
        }
        let text = |x: &SnapshotCopy| x.path.to_string_lossy().into_owned();
        let gone: Vec<String> = own
            .iter()
            .filter(|x| !x.on_source && x.result.off_disk())
            .map(|x| text(x))
            .collect();
        let target_of = |path: &Path| {
            job.config
                .targets
                .iter()
                .find(|t| path == Path::new(&t.mount).join(&c.source).join(c.dirname()))
        };
        let left = || own.iter().filter(|x| x.result.left_behind());
        let survivor = kept_longest(
            left()
                .filter(|x| !x.on_source)
                .filter_map(|x| Some((longest_window_days(&target_of(&x.path)?.retention), x))),
        )
        .or_else(|| left().find(|x| x.on_source))
        .or_else(|| left().next())
        .map(|x| text(x));
        if let Err(e) = job
            .database
            .drop_snapshot_copies(c.id, &gone, survivor.as_deref())
        {
            errors.push(format!("{}: {e}", c.dirname()));
        }
    }
    if let Err(e) = job.database.prune_snapshots(&doomed) {
        errors.push(format!("{} snapshot(s) not pruned: {e}", doomed.len()));
    }
    errors
}

/// For each affected live series and target: whether the source and the
/// target still hold one snapshot in common, which is what btrbk needs to send
/// the next one incrementally.
fn resend_notes(job: &DeletionJob<'_>, plan: &ForgetPlan, copies: &[SnapshotCopy]) -> Vec<String> {
    let removed: BTreeSet<&Path> = copies
        .iter()
        .filter(|c| matches!(c.result, CopyResult::Deleted | CopyResult::WouldDelete))
        .map(|c| c.path.as_path())
        .collect();
    // `None` when the directory cannot be read: unknown, never "empty".
    let remaining = |dir: &Path, series: &str| -> Option<BTreeSet<String>> {
        let names: Vec<String> = std::fs::read_dir(dir)
            .ok()?
            .map(|e| e.map(|e| e.file_name().to_string_lossy().into_owned()))
            .collect::<Result<_, _>>()
            .ok()?;
        Some(
            crate::expire::series_snapshots(&names, series)
                .into_iter()
                .filter(|n| !removed.contains(dir.join(n).as_path()))
                .collect(),
        )
    };
    let affected: BTreeSet<(&str, &str)> = plan
        .candidates
        .iter()
        .map(|c| (c.source.as_str(), c.series.as_str()))
        .collect();
    let mut notes = Vec::new();
    for (subdir, series) in affected {
        for source in &job.config.sources {
            let live = resolve_snapshot_names(&source.subvolumes)
                .iter()
                .zip(&source.subvolumes)
                .any(|(name, entry)| name == series && entry.retired.is_none());
            if !live || normalise_dir(source_subdir(source)) != normalise_dir(subdir) {
                continue;
            }
            let volume = Path::new(&source.volume);
            let here = (job.is_mountpoint)(volume)
                .then(|| remaining(&volume.join(&source.snapshot_dir), series))
                .flatten();
            for target in source_targets(job.config, source) {
                let there = job
                    .verified
                    .roots
                    .contains(&target.mount)
                    .then(|| remaining(&Path::new(&target.mount).join(subdir), series))
                    .flatten();
                let cost = match (&here, &there) {
                    (Some(a), Some(b)) if a.is_disjoint(b) => {
                        "sent in full (no snapshot left on both sides)"
                    }
                    (Some(_), Some(_)) => "incremental (another snapshot is on both sides)",
                    _ => "unknown (one side could not be read)",
                };
                notes.push(format!("{series} to {}: {cost}", target.label));
            }
        }
    }
    notes
}

/// The report of a `forget`/`purge`: every copy with its place and path.
pub fn format_deletion(plan: &ForgetPlan, outcome: &DeletionOutcome, dry_run: bool) -> String {
    let mut r = format!(
        "Matched {} snapshot(s) across {} series:\n",
        plan.candidates.len(),
        plan.series.len()
    );
    let width = outcome
        .copies
        .iter()
        .map(|c| c.place.len())
        .max()
        .unwrap_or(0);
    for c in &plan.candidates {
        r.push_str(&format!("  {}\n", c.dirname()));
        for copy in outcome.copies.iter().filter(|x| x.snapshot_id == c.id) {
            let (word, why) = match &copy.result {
                CopyResult::WouldDelete => ("would delete", None),
                CopyResult::Deleted => ("deleted", None),
                CopyResult::AlreadyGone => ("already gone", None),
                CopyResult::Skipped(why) => ("SKIPPED", Some(why)),
                CopyResult::Failed(why) => ("FAILED", Some(why)),
                CopyResult::Kept(why) => ("kept", Some(why)),
            };
            r.push_str(&format!(
                "    {word:<12}  {:<width$}  {}{}\n",
                copy.place,
                copy.path.display(),
                why.map(|w| format!("  ({w})")).unwrap_or_default()
            ));
        }
    }
    if !outcome.resend.is_empty() {
        r.push_str("\nNext backup:\n");
        for note in &outcome.resend {
            r.push_str(&format!("  {note}\n"));
        }
    }
    if !outcome.not_looked_at.is_empty() {
        r.push_str("\nNot looked at, may hold a copy the index does not know:\n");
        for note in &outcome.not_looked_at {
            r.push_str(&format!("  {note}\n"));
        }
    }
    let left = outcome.left_behind();
    if dry_run {
        r.push_str(&format!(
            "\nDry run: nothing was deleted. {} copies would be deleted, {left} could not be.\n",
            outcome.count(|x| *x == CopyResult::WouldDelete)
        ));
    } else {
        r.push_str(&format!(
            "\nDeleted {} copies, {left} left behind.\n",
            outcome.count(|x| *x == CopyResult::Deleted)
        ));
        if left > 0 {
            r.push_str(
                "The index keeps each snapshot with a copy left behind: fix the cause and run this again.\n",
            );
        }
    }
    for e in &outcome.index_errors {
        r.push_str(&format!("INDEX NOT UPDATED: {e}\n"));
    }
    r
}

/// What a `forget`/`purge` that found a lock held prints.
pub fn format_deferred(why: &str, json: bool) -> String {
    if json {
        serde_json::json!({ "deferred": true, "reason": why }).to_string()
    } else {
        format!("Deferred — {why}; nothing was deleted")
    }
}

/// The exact command that deletes one copy: `btrfs subvolume delete` only,
/// never `rm -rf`, and never a `ro` flip. Kept apart from the spawn so
/// the "delete only, nothing else" contract can be read back without a
/// filesystem to delete from.
fn delete_command(path: &Path) -> std::process::Command {
    let mut cmd = std::process::Command::new("btrfs");
    cmd.args(["subvolume", "delete"]).arg(path);
    cmd
}

/// Turn what the spawn returned into the caller's verdict.
///
/// Only a zero exit status is a deletion. A spawn failure and a nonzero exit
/// are both `Err`: the caller keeps the index record of a copy that is still
/// on disk, so neither may read as success.
fn delete_outcome(spawned: std::io::Result<std::process::Output>) -> Result<(), String> {
    let out = spawned.map_err(|e| format!("could not run btrfs: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snap(id: i64, name: &str, path: &str) -> Snapshot {
        Snapshot {
            id,
            name: name.to_string(),
            ts: "20260824T0300".to_string(),
            source: "projects".to_string(),
            path: path.to_string(),
            indexed_at: 0,
        }
    }

    fn fixture() -> Vec<Snapshot> {
        vec![
            snap(
                1,
                "Proj-cowork-linux",
                "/mnt/t/projects/Proj-cowork-linux.20260822",
            ),
            snap(
                2,
                "Proj-cowork-linux",
                "/mnt/t/projects/Proj-cowork-linux.20260823",
            ),
            snap(
                3,
                "Proj-cowork-desktop",
                "/mnt/t/projects/Proj-cowork-desktop.20260824",
            ),
            snap(4, "audiobooks", "/mnt/t/audiobooks/audiobooks.20260824"),
        ]
    }

    #[test]
    fn forget_refuses_a_pattern_that_reaches_a_live_series() {
        // THE guard. `*cowork*` also matches the series btrbk is still writing,
        // so it must refuse rather than delete the live chain alongside the
        // stranded one.
        let live = vec!["Proj-cowork-desktop".to_string()];
        let err = plan_forget(&fixture(), "Proj-cowork*", &live).unwrap_err();
        assert_eq!(err, ForgetRefusal::LiveSeries("Proj-cowork-desktop".into()));
    }

    fn source(subvols: &[(&str, Option<&str>, Option<&str>)]) -> crate::config::Source {
        crate::config::Source {
            label: "ssd".into(),
            volume: "/ssd".into(),
            subvolumes: subvols
                .iter()
                .map(
                    |(name, snapshot_name, retired)| crate::config::SubvolConfig {
                        name: name.to_string(),
                        snapshot_name: snapshot_name.map(str::to_string),
                        retired: retired.map(str::to_string),
                        ..Default::default()
                    },
                )
                .collect(),
            device: "/dev/null".into(),
            snapshot_dir: ".btrbk-snapshots".into(),
            target_subdirs: Vec::new(),
            target_labels: Vec::new(),
            static_subvolumes: Vec::new(),
        }
    }

    #[test]
    fn a_top_level_is_protected_while_live_and_a_live_entry_only_by_live() {
        // bd DAS-Backup-Manager-s5jv.3: a top level is never expired, retired
        // or not; a live entry is protected by `live` alone.
        let sources = [source(&[
            ("live", Some("ssd-live"), None),
            (".", Some("ssd-toplevel"), None),
        ])];
        assert_eq!(
            protected_series(&[], &sources),
            vec!["ssd-toplevel".to_string()]
        );
    }

    #[test]
    fn forget_refuses_a_pattern_that_reaches_a_retired_series() {
        // bd DAS-Backup-Manager-ow2a: a retired entry is not in btrbk.conf, so
        // `live` lacks it, but its backups are kept until expiry says so.
        let sources = [source(&[
            ("live", Some("ssd-live"), None),
            ("gone", Some("ssd-gone"), Some("2026-10-01")),
            (".", Some("ssd-toplevel"), Some("2026-10-01")),
        ])];
        let live = vec!["ssd-live".to_string()];
        let protected = protected_series(&live, &sources);
        let snaps = vec![
            snap(1, "ssd-gone", "/mnt/t/ssd/ssd-gone.20261001"),
            snap(2, "ssd-toplevel", "/mnt/t/ssd/ssd-toplevel.20261001"),
            snap(3, "ssd-stranded", "/mnt/t/ssd/ssd-stranded.20260901"),
        ];
        assert_eq!(
            plan_forget(&snaps, "ssd-gone", &protected).unwrap_err(),
            ForgetRefusal::LiveSeries("ssd-gone".into())
        );
        assert_eq!(
            plan_forget(&snaps, "ssd-top*", &protected).unwrap_err(),
            ForgetRefusal::LiveSeries("ssd-toplevel".into())
        );
        // A series no entry names, live or retired, is still forgettable.
        let plan = plan_forget(&snaps, "ssd-stranded", &protected).unwrap();
        assert_eq!(plan.candidates.len(), 1);
    }

    #[test]
    fn forget_selects_only_the_stranded_series() {
        let live = vec!["Proj-cowork-desktop".to_string()];
        let plan = plan_forget(&fixture(), "Proj-cowork-linux", &live).unwrap();
        assert_eq!(plan.candidates.len(), 2);
        assert!(
            plan.candidates
                .iter()
                .all(|c| c.series == "Proj-cowork-linux")
        );
        assert_eq!(plan.series.len(), 1);
    }

    #[test]
    fn forget_reports_no_match_rather_than_deleting_nothing_quietly() {
        let live = vec![];
        assert_eq!(
            plan_forget(&fixture(), "nothing-like-this", &live).unwrap_err(),
            ForgetRefusal::NoMatch
        );
    }

    #[test]
    fn forget_guard_is_not_defeated_by_an_exact_live_name() {
        let live = vec!["audiobooks".to_string()];
        assert_eq!(
            plan_forget(&fixture(), "audiobooks", &live).unwrap_err(),
            ForgetRefusal::LiveSeries("audiobooks".into())
        );
    }

    #[test]
    fn purge_selects_by_id_and_ignores_the_live_guard() {
        // Purging a leaked secret must be able to touch the live series — that
        // is the case it exists for.
        let plan = plan_purge(&fixture(), &[3, 4]).unwrap();
        assert_eq!(plan.candidates.len(), 2);
        assert!(plan.series.contains("Proj-cowork-desktop"));
        assert!(plan.series.contains("audiobooks"));
    }

    #[test]
    fn purge_with_no_matching_ids_refuses() {
        assert_eq!(
            plan_purge(&fixture(), &[999]).unwrap_err(),
            ForgetRefusal::NoMatch
        );
    }

    #[test]
    fn parses_snapshot_names_from_a_btrbk_config() {
        let conf = "\
volume /.btrfs-hdd
  snapshot_dir .btrbk-snapshots
  subvolume             ClaudeCodeProjects/adaptive-tuning-agent
    snapshot_name       ClaudeCodeProjects-adaptive-tuning-agent

  subvolume             ClaudeCodeProjects/the-last-shave
    snapshot_name       ClaudeCodeProjects-the-last-shave
";
        assert_eq!(
            parse_live_snapshot_names(conf),
            vec![
                "ClaudeCodeProjects-adaptive-tuning-agent".to_string(),
                "ClaudeCodeProjects-the-last-shave".to_string(),
            ]
        );
    }

    #[test]
    fn ignores_lines_that_merely_start_similarly() {
        // `snapshot_dir` must not be read as a `snapshot_name`.
        let conf = "  snapshot_dir .btrbk-snapshots\n  snapshot_preserve_min 2d\n";
        assert!(parse_live_snapshot_names(conf).is_empty());
    }

    #[test]
    fn live_names_are_read_from_the_file_btrbk_reads() {
        let dir = tempfile::tempdir().unwrap();
        let conf = dir.path().join("btrbk.conf");
        std::fs::write(
            &conf,
            "volume /.btrfs-nvme\n  subvolume @\n    snapshot_name root\n  subvolume @home\n    snapshot_name home\n",
        )
        .unwrap();
        assert_eq!(
            live_snapshot_names(&conf).unwrap(),
            vec!["root".to_string(), "home".to_string()]
        );

        // A config declaring no series is an empty list, not a placeholder
        // entry: the forget guard globs against every element.
        let empty = dir.path().join("empty.conf");
        std::fs::write(&empty, "timestamp_format long\n").unwrap();
        assert_eq!(live_snapshot_names(&empty).unwrap(), Vec::<String>::new());
    }

    #[test]
    fn live_names_include_the_state_conf_beside_btrbk_conf() {
        let dir = tempfile::tempdir().unwrap();
        let conf = dir.path().join("btrbk.conf");
        std::fs::write(&conf, "volume /v\n  subvolume @\n    snapshot_name root\n").unwrap();
        // No state file: the main names alone.
        assert_eq!(
            live_snapshot_names(&conf).unwrap(),
            vec!["root".to_string()]
        );
        std::fs::write(
            dir.path().join("btrbk-state.conf"),
            "volume /v\n  subvolume @state\n    snapshot_name das-state\n",
        )
        .unwrap();
        let names = live_snapshot_names(&conf).unwrap();
        assert_eq!(names, vec!["root".to_string(), "das-state".to_string()]);
        // So forget refuses the state series.
        assert_eq!(
            plan_forget(&[], "das-state*", &names).unwrap_err(),
            ForgetRefusal::LiveSeries("das-state".into())
        );
        let map = live_subvol_snapshot_names(&conf).unwrap();
        assert_eq!(map.get("@state").map(String::as_str), Some("das-state"));
        assert_eq!(map.get("@").map(String::as_str), Some("root"));
    }

    #[test]
    fn an_unreadable_state_conf_is_an_error_like_the_main_one() {
        let dir = tempfile::tempdir().unwrap();
        let conf = dir.path().join("btrbk.conf");
        std::fs::write(&conf, "volume /v\n").unwrap();
        // A directory where the file belongs: present but unreadable.
        std::fs::create_dir(dir.path().join("btrbk-state.conf")).unwrap();
        assert!(live_snapshot_names(&conf).is_err());
        assert!(live_subvol_snapshot_names(&conf).is_err());
    }

    #[test]
    fn an_unreadable_btrbk_conf_is_an_error_not_an_empty_live_list() {
        // An empty list would mean "nothing is live", and `plan_forget` would
        // then let a pattern take an active chain. The caller refuses to
        // continue on Err, so Err is what an absent file must produce.
        let dir = tempfile::tempdir().unwrap();
        let err = live_snapshot_names(&dir.path().join("absent.conf")).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
    }

    #[test]
    fn delete_runs_btrfs_subvolume_delete_on_exactly_the_given_path() {
        let cmd = delete_command(Path::new("/mnt/t/projects/Proj.20260822"));
        assert_eq!(cmd.get_program(), "btrfs");
        let args: Vec<_> = cmd.get_args().collect();
        assert_eq!(
            args,
            ["subvolume", "delete", "/mnt/t/projects/Proj.20260822"]
        );
    }

    fn sh(script: &str) -> std::io::Result<std::process::Output> {
        std::process::Command::new("sh")
            .args(["-c", script])
            .output()
    }

    #[test]
    fn delete_outcome_is_success_only_on_a_zero_exit() {
        // Stderr chatter on a successful delete is still a success.
        assert_eq!(delete_outcome(sh("echo note >&2; exit 0")), Ok(()));
        assert_eq!(
            delete_outcome(sh(
                "echo '  ERROR: Could not statfs: No such file  ' >&2; exit 1"
            )),
            Err("ERROR: Could not statfs: No such file".to_string())
        );
    }

    #[test]
    fn delete_outcome_reports_a_tool_that_could_not_be_run() {
        let dir = tempfile::tempdir().unwrap();
        let spawned = std::process::Command::new(dir.path().join("no-such-btrfs")).output();
        let err = delete_outcome(spawned).unwrap_err();
        assert!(err.starts_with("could not run btrfs: "), "got: {err}");
    }

    // --- every copy (bd DAS-Backup-Manager-eg4j.27) ---

    use std::os::unix::process::ExitStatusExt;

    /// Stands in for btrfs on plain directories: removes the one it is given
    /// unless its path holds `refuse`, and records every path it was asked for.
    #[derive(Default)]
    struct Deleter {
        refuse: Option<&'static str>,
        asked: std::cell::RefCell<Vec<PathBuf>>,
    }

    impl CommandRunner for Deleter {
        fn output(&self, cmd: &mut std::process::Command) -> std::io::Result<std::process::Output> {
            assert_eq!(cmd.get_program(), "btrfs");
            let path = PathBuf::from(cmd.get_args().last().unwrap());
            self.asked.borrow_mut().push(path.clone());
            let refused = self
                .refuse
                .is_some_and(|r| path.to_string_lossy().contains(r));
            if !refused {
                std::fs::remove_dir(&path)?;
            }
            Ok(std::process::Output {
                status: std::process::ExitStatus::from_raw(if refused { 256 } else { 0 }),
                stdout: Vec::new(),
                stderr: b"ERROR: busy".to_vec(),
            })
        }
        fn stream(
            &self,
            _: &mut std::process::Command,
            _: &mut dyn FnMut(&str),
        ) -> std::io::Result<std::process::Output> {
            unreachable!("a deletion never streams")
        }
    }

    const OLD: &str = "home.20261224T0306";
    const NEW: &str = "home.20261225T0308";
    const PLACES: [&str; 4] = ["a/nvme", "b/nvme", "c/nvme", "src/.btrbk-snapshots"];

    /// Three targets and a source, each holding two snapshots of `home`; both
    /// indexed from `a`, all three target copies recorded.
    struct Rig {
        dir: tempfile::TempDir,
        config: Config,
        db: Database,
        ids: Vec<i64>,
    }

    impl Rig {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().display().to_string();
            let mut text = format!(
                "[general]\nversion = \"1\"\ninstall_prefix = \"/usr\"\ndb_path = \"/x.db\"\n\
                 [init]\nsystem = \"systemd\"\n\
                 [schedule]\nincremental = \"03:00\"\nfull = \"Sun 04:00\"\nrandomized_delay_min = 0\n\
                 [[source]]\nlabel = \"nvme\"\nvolume = \"{root}/src\"\n\
                 device = \"/dev/null\"\nsubvolumes = [{{ name = \"@home\" }}]\n"
            );
            for t in ["a", "b", "c"] {
                text.push_str(&format!(
                    "[[target]]\nlabel = \"{t}\"\nserial = \"S{t}\"\nmount = \"{root}/{t}\"\n\
                     role = \"primary\"\n[target.retention]\ndaily = 7\n"
                ));
            }
            text.push_str(
                "[esp]\nenabled = false\n[email]\nenabled = false\n[gui]\nenabled = false\n",
            );
            let config = Config::from_toml(&text).unwrap();
            let db = Database::open(":memory:").unwrap();
            let mut ids = Vec::new();
            for name in [OLD, NEW] {
                std::fs::create_dir_all(dir.path().join("src/.btrbk-snapshots").join(name))
                    .unwrap();
                let ts = name.strip_prefix("home.").unwrap();
                let id = db
                    .insert_snapshot("home", ts, "nvme", &format!("{root}/a/nvme/{name}"))
                    .unwrap();
                for t in ["a", "b", "c"] {
                    let path = dir.path().join(t).join("nvme").join(name);
                    std::fs::create_dir_all(&path).unwrap();
                    db.record_snapshot_target(id, &format!("{root}/{t}"), path.to_str().unwrap())
                        .unwrap();
                }
                ids.push(id);
            }
            Self {
                dir,
                config,
                db,
                ids,
            }
        }

        fn path(&self, rel: &str) -> PathBuf {
            self.dir.path().join(rel)
        }

        fn plan(&self) -> ForgetPlan {
            plan_purge(&self.db.list_snapshots().unwrap(), &self.ids[1..]).unwrap()
        }

        /// Run on the newest snapshot, with the targets `mounted`.
        fn run(
            &self,
            mounted: &[&str],
            runner: &Deleter,
            purge: bool,
            dry_run: bool,
        ) -> DeletionOutcome {
            let verified = VerifiedRoots {
                roots: mounted
                    .iter()
                    .map(|t| self.path(t).display().to_string())
                    .collect(),
                ..Default::default()
            };
            let job = DeletionJob {
                config: &self.config,
                database: &self.db,
                verified: &verified,
                is_mountpoint: &|_| true,
                runner,
                delete_on_source: purge,
                dry_run,
            };
            delete_copies(&job, &self.plan()).unwrap()
        }

        fn indexed(&self) -> bool {
            self.db.snapshot_path_by_id(self.ids[1]).unwrap().is_some()
        }
    }

    /// The row takes the surviving copy its target keeps longest, not the
    /// first in target order, as reconcile does (bd DAS-Backup-Manager-eg4j.39).
    /// Which copies go is the same either way.
    #[test]
    fn the_row_takes_the_surviving_copy_that_is_kept_longest() {
        let mut rig = Rig::new();
        rig.config.targets[2].retention.monthly = 12;
        rig.run(&["a"], &Deleter::default(), false, false);
        assert!(!rig.path("a/nvme").join(NEW).exists());
        for kept in ["b", "c"] {
            assert!(rig.path(kept).join("nvme").join(NEW).exists(), "{kept}");
        }
        assert!(rig.path("src/.btrbk-snapshots").join(NEW).exists());
        assert_eq!(
            rig.db.snapshot_path_by_id(rig.ids[1]).unwrap(),
            Some(rig.path("c/nvme").join(NEW).display().to_string())
        );
    }

    #[test]
    fn purge_deletes_the_copy_on_every_target_and_on_the_source() {
        let rig = Rig::new();
        let out = rig.run(&["a", "b", "c"], &Deleter::default(), true, false);
        for place in PLACES {
            assert!(
                !rig.path(place).join(NEW).exists(),
                "a copy is still in {place}"
            );
            assert!(rig.path(place).join(OLD).exists(), "{place} lost another");
        }
        assert!(out.complete());
        assert!(!rig.indexed());
        assert_eq!(rig.db.list_snapshots().unwrap().len(), 1);
    }

    #[test]
    fn a_copy_the_index_never_recorded_is_deleted_too() {
        let rig = Rig::new();
        let unrecorded = rig.path("b/nvme").join(NEW).display().to_string();
        rig.db
            .drop_snapshot_copies(rig.ids[1], &[unrecorded], None)
            .unwrap();
        let out = rig.run(&["a", "b", "c"], &Deleter::default(), true, false);
        assert!(out.complete());
        assert!(!rig.path("b/nvme").join(NEW).exists());
    }

    #[test]
    fn forget_leaves_the_source_copy_and_says_where_it_is() {
        let rig = Rig::new();
        let plan = rig.plan();
        let out = rig.run(&["a", "b", "c"], &Deleter::default(), false, false);
        let source = rig.path("src/.btrbk-snapshots").join(NEW);
        assert!(source.exists());
        assert!(!rig.path("c/nvme").join(NEW).exists());
        assert!(out.complete());
        assert!(!rig.indexed());
        let text = format_deletion(&plan, &out, false);
        assert!(text.contains("kept"), "{text}");
        assert!(text.contains(&source.display().to_string()), "{text}");
    }

    #[test]
    fn a_copy_on_an_unmounted_target_is_reported_and_found_again_after_a_walk() {
        let rig = Rig::new();
        let out = rig.run(&["a", "b"], &Deleter::default(), true, false);
        assert!(!out.complete());
        assert!(rig.path("c/nvme").join(NEW).exists());
        // Only the copy that is left keeps a record.
        let left = rig.db.targets_for_snapshot(rig.ids[1]).unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(
            left[0].1,
            rig.path("c/nvme").join(NEW).display().to_string()
        );
        // The nightly reconcile, with `c` still away, must not drop the row.
        let roots = ["a", "b", "c"].map(|t| rig.path(t).display().to_string());
        let plan = crate::reconcile::plan_reconcile(
            &rig.db.list_snapshots().unwrap(),
            &roots[..2],
            &roots,
            crate::reconcile::path_exists,
        );
        assert!(plan.is_empty(), "the kept record would be pruned: {plan:?}");
        // The target is back: the same command finishes the job.
        let out = rig.run(&["a", "b", "c"], &Deleter::default(), true, false);
        assert!(out.complete());
        assert!(!rig.path("c/nvme").join(NEW).exists());
        assert!(!rig.indexed());
    }

    #[test]
    fn a_failed_delete_keeps_the_snapshot_in_the_index_and_is_not_complete() {
        for refuse in ["/a/nvme/", "/src/"] {
            let rig = Rig::new();
            let runner = Deleter {
                refuse: Some(refuse),
                ..Default::default()
            };
            let out = rig.run(&["a", "b", "c"], &runner, true, false);
            assert!(!out.complete());
            assert_eq!(out.count(|r| *r == CopyResult::Deleted), 3);
            assert!(rig.indexed(), "{refuse}: a second run would find nothing");
        }
    }

    #[test]
    fn a_dry_run_lists_every_copy_and_touches_nothing() {
        let rig = Rig::new();
        let runner = Deleter::default();
        let out = rig.run(&["a", "b"], &runner, true, true);
        assert!(runner.asked.borrow().is_empty());
        assert_eq!(rig.db.targets_for_snapshot(rig.ids[1]).unwrap().len(), 3);
        let text = format_deletion(&rig.plan(), &out, true);
        for place in PLACES {
            let path = rig.path(place).join(NEW).display().to_string();
            assert!(text.contains(&path), "{place} missing:\n{text}");
        }
        assert!(text.contains("SKIPPED"), "{text}");
        assert!(
            text.contains("3 copies would be deleted, 1 could not be"),
            "{text}"
        );
    }

    #[test]
    fn a_recorded_path_that_is_not_the_snapshots_own_is_never_deleted() {
        let rig = Rig::new();
        for (root, rel) in [("a", "a/@"), ("b", "b/nvme/../@home"), ("c", "c/nvme/home")] {
            std::fs::create_dir_all(rig.path(rel)).unwrap();
            let root = rig.path(root).display().to_string();
            rig.db
                .record_snapshot_target(
                    rig.ids[1],
                    &root,
                    &format!("{}/{rel}", rig.dir.path().display()),
                )
                .unwrap();
        }
        let runner = Deleter::default();
        let out = rig.run(&["a", "b", "c"], &runner, true, false);
        assert!(!out.complete());
        assert!(runner.asked.borrow().iter().all(|p| p.ends_with(NEW)));
        // The real copies are still found, by looking.
        assert_eq!(out.count(|r| *r == CopyResult::Deleted), 4);
    }

    #[test]
    fn a_link_in_place_of_a_copy_is_skipped() {
        let rig = Rig::new();
        let copy = rig.path("b/nvme").join(NEW);
        std::fs::remove_dir(&copy).unwrap();
        std::os::unix::fs::symlink(rig.path("b/nvme").join(OLD), &copy).unwrap();
        let runner = Deleter::default();
        let out = rig.run(&["a", "b", "c"], &runner, true, false);
        assert!(!out.complete());
        assert!(rig.path("b/nvme").join(OLD).exists());
        assert!(rig.indexed());
        assert!(matches!(result_at(&out, &copy), CopyResult::Skipped(_)));
        assert!(
            !runner.asked.borrow().contains(&copy),
            "btrfs was run on it"
        );
    }

    #[test]
    fn a_source_without_an_entry_for_the_series_is_not_deleted_from() {
        let mut rig = Rig::new();
        rig.config.sources[0].subvolumes[0].name = "@other".into();
        let out = rig.run(&["a", "b", "c"], &Deleter::default(), true, false);
        assert!(rig.path("src/.btrbk-snapshots").join(NEW).exists());
        assert!(!out.complete());
    }

    #[test]
    fn the_next_backup_note_follows_what_both_sides_still_hold() {
        let rig = Rig::new();
        std::fs::remove_dir(rig.path("b/nvme").join(OLD)).unwrap();
        let out = rig.run(&["a", "b"], &Deleter::default(), true, true);
        let note = |t: &str| {
            let head = format!("home to {t}: ");
            out.resend
                .iter()
                .find_map(|n| n.strip_prefix(&head))
                .unwrap_or_else(|| panic!("no note for {t}: {:?}", out.resend))
                .to_string()
        };
        assert!(note("a").starts_with("incremental"));
        assert!(note("b").starts_with("sent in full"));
        assert!(note("c").starts_with("unknown"));
    }

    impl Rig {
        /// What the next walk does with every target mounted.
        fn reconcile(&self) {
            let roots = ["a", "b", "c"].map(|t| self.path(t).display().to_string());
            let plan = crate::reconcile::plan_reconcile(
                &self.db.list_snapshots().unwrap(),
                &roots,
                &roots,
                crate::reconcile::path_exists,
            );
            self.db.prune_snapshots(&plan.doomed).unwrap();
        }
    }

    #[test]
    fn a_surviving_source_copy_is_found_again_after_a_walk() {
        let rig = Rig::new();
        let runner = Deleter {
            refuse: Some("/src/"),
            ..Default::default()
        };
        assert!(!rig.run(&["a", "b", "c"], &runner, true, false).complete());
        rig.reconcile();
        assert!(rig.indexed(), "the source copy is left and nothing says so");
        let out = rig.run(&["a", "b", "c"], &Deleter::default(), true, false);
        assert!(out.complete(), "{:?}", out.copies);
        assert!(!rig.path("src/.btrbk-snapshots").join(NEW).exists());
        assert!(!rig.indexed());
    }

    #[test]
    fn a_source_copy_removed_by_hand_lets_the_next_run_finish() {
        let rig = Rig::new();
        let runner = Deleter {
            refuse: Some("/src/"),
            ..Default::default()
        };
        assert!(!rig.run(&["a", "b", "c"], &runner, true, false).complete());
        std::fs::remove_dir(rig.path("src/.btrbk-snapshots").join(NEW)).unwrap();
        let out = rig.run(&["a", "b", "c"], &Deleter::default(), true, false);
        assert!(out.complete(), "{:?}", out.copies);
        assert!(!rig.indexed());
    }

    #[test]
    fn dropping_a_retired_mount_path_keeps_the_record_of_a_real_copy() {
        let rig = Rig::new();
        // Sorts before `c`, and no target is configured there.
        let old = rig.path("a-old").display().to_string();
        rig.db
            .record_snapshot_target(rig.ids[1], &old, &format!("{old}/nvme/{NEW}"))
            .unwrap();
        assert!(
            !rig.run(&["a", "b"], &Deleter::default(), true, false)
                .complete()
        );
        // What the report advises: `btrdasd reconcile --forget-root <old>`.
        let ids = rig.db.snapshots_under_root(&old).unwrap();
        rig.db.prune_snapshots(&ids).unwrap();
        assert!(rig.indexed(), "the copy on c is left and nothing says so");
    }

    // --- each guard on its own (bd DAS-Backup-Manager-eg4j.29) ---

    fn result_at<'a>(out: &'a DeletionOutcome, path: &Path) -> &'a CopyResult {
        let mut found = out.copies.iter().filter(|c| c.path == path);
        let copy = found.next().unwrap_or_else(|| {
            panic!("{} is not reported: {:?}", path.display(), out.copies);
        });
        assert!(found.next().is_none(), "{} twice", path.display());
        &copy.result
    }

    #[test]
    fn one_component_takes_a_plain_name_only() {
        assert!(one_component(NEW));
        for name in ["", ".", "..", "/", "/x", "a/b", "a/", "./a", "../a"] {
            assert!(!one_component(name), "{name:?}");
        }
    }

    #[test]
    fn a_row_whose_directory_leads_off_the_target_deletes_nothing() {
        let rig = Rig::new();
        // `<target>/../<snapshot>` exists, and is exactly what the row names.
        std::fs::create_dir(rig.path(NEW)).unwrap();
        let root = rig.path("a").display().to_string();
        let path = format!("{root}/../{NEW}");
        rig.db
            .record_snapshot_target(rig.ids[1], &root, &path)
            .unwrap();
        let mut plan = rig.plan();
        plan.candidates[0].source = "..".into();
        plan.candidates[0].path = PathBuf::from(&path);
        let runner = Deleter::default();
        let verified = VerifiedRoots {
            roots: ["a", "b", "c"]
                .map(|t| rig.path(t).display().to_string())
                .to_vec(),
            ..Default::default()
        };
        let job = DeletionJob {
            config: &rig.config,
            database: &rig.db,
            verified: &verified,
            is_mountpoint: &|_| true,
            runner: &runner,
            delete_on_source: true,
            dry_run: false,
        };
        let out = delete_copies(&job, &plan).unwrap();
        assert!(runner.asked.borrow().is_empty(), "{:?}", runner.asked);
        assert!(matches!(
            result_at(&out, Path::new(&path)),
            CopyResult::Skipped(_)
        ));
        // The three recorded paths; none was made up from the bad directory.
        let on_targets = out.copies.iter().filter(|x| !x.on_source).count();
        assert_eq!(on_targets, 3, "{:?}", out.copies);
        // No source sends to `..`, so the one on the source is only named.
        assert_eq!(out.left_behind(), 4);
        assert!(rig.path(NEW).exists());
    }

    #[test]
    fn a_linked_directory_is_not_followed_to_a_copy() {
        let rig = Rig::new();
        std::fs::rename(rig.path("b/nvme"), rig.path("elsewhere")).unwrap();
        std::os::unix::fs::symlink(rig.path("elsewhere"), rig.path("b/nvme")).unwrap();
        let copy = rig.path("b/nvme").join(NEW);
        let runner = Deleter::default();
        let out = rig.run(&["a", "b", "c"], &runner, true, false);
        assert!(matches!(result_at(&out, &copy), CopyResult::Skipped(_)));
        assert!(!runner.asked.borrow().contains(&copy));
        assert!(rig.path("elsewhere").join(NEW).exists());
        assert!(rig.indexed());
    }

    #[test]
    fn only_a_name_that_is_certainly_absent_is_already_gone() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(look(dir.path(), NEW), CopyResult::AlreadyGone);
        // Too long to look up: an error that is not "absent", for root too.
        let unreadable = look(dir.path(), &"x".repeat(300));
        assert!(
            matches!(&unreadable, CopyResult::Skipped(why) if why.contains("cannot be read")),
            "{unreadable:?}"
        );
    }

    #[test]
    fn each_copy_is_reported_under_its_own_target_with_that_targets_reason() {
        let rig = Rig::new();
        let root = |t: &str| rig.path(t).display().to_string();
        let verified = VerifiedRoots {
            roots: vec![root("a")],
            refused: vec![
                (root("b"), "b is another filesystem".into()),
                (root("c"), "c is not a top level".into()),
            ],
            ..Default::default()
        };
        let plan = rig.plan();
        let judge = |t: &str| {
            let job = DeletionJob {
                config: &rig.config,
                database: &rig.db,
                verified: &verified,
                is_mountpoint: &|_| true,
                runner: &Deleter::default(),
                delete_on_source: true,
                dry_run: true,
            };
            judge_target_path(
                &job,
                &plan.candidates[0],
                &rig.path(t).join("nvme").join(NEW),
            )
        };
        assert_eq!(judge("a"), ("target a".into(), CopyResult::WouldDelete));
        for (t, why) in [
            ("b", "b is another filesystem"),
            ("c", "c is not a top level"),
        ] {
            assert_eq!(
                judge(t),
                (format!("target {t}"), CopyResult::Skipped(why.into()))
            );
        }
    }

    #[test]
    fn the_copies_of_two_sources_sending_to_one_directory_both_go() {
        let mut rig = Rig::new();
        // `again` is the same volume twice, `other` a second one.
        for (label, volume) in [("again", "src"), ("other", "src2")] {
            let mut source = rig.config.sources[0].clone();
            source.label = label.into();
            source.volume = rig.path(volume).display().to_string();
            source.target_subdirs = vec!["nvme".into()];
            rig.config.sources.push(source);
        }
        let second = rig.path("src2/.btrbk-snapshots").join(NEW);
        std::fs::create_dir_all(&second).unwrap();
        let first = rig.path("src/.btrbk-snapshots").join(NEW);
        let out = rig.run(&["a", "b", "c"], &Deleter::default(), true, false);
        assert_eq!(result_at(&out, &first), &CopyResult::Deleted);
        assert_eq!(result_at(&out, &second), &CopyResult::Deleted);
        assert!(!first.exists() && !second.exists());
        assert!(out.complete(), "{:?}", out.copies);
    }

    #[test]
    fn a_source_copy_that_cannot_be_judged_holds_up_a_purge_but_not_a_forget() {
        for purge in [true, false] {
            let rig = Rig::new();
            let copy = rig.path("src/.btrbk-snapshots").join(NEW);
            std::fs::remove_dir(&copy).unwrap();
            std::fs::write(&copy, "").unwrap();
            let out = rig.run(&["a", "b", "c"], &Deleter::default(), purge, false);
            let result = result_at(&out, &copy);
            if purge {
                assert!(matches!(result, CopyResult::Skipped(_)), "{result:?}");
            } else {
                assert!(matches!(result, CopyResult::Kept(_)), "{result:?}");
            }
            assert_eq!(out.complete(), !purge);
            assert_eq!(rig.indexed(), purge);
        }
    }

    #[test]
    fn a_retired_series_gets_no_next_backup_note() {
        let mut rig = Rig::new();
        let notes = |rig: &Rig| {
            rig.run(&["a", "b", "c"], &Deleter::default(), true, true)
                .resend
        };
        assert_eq!(notes(&rig).len(), 3);
        rig.config.sources[0].subvolumes[0].retired = Some("2026-12-24".into());
        assert_eq!(notes(&rig), Vec::<String>::new());
    }

    #[test]
    fn the_report_says_what_to_do_only_when_there_is_something_to_do() {
        const NOTES: &str = "\nNext backup:\n  home to a: ";
        const AGAIN: &str = "fix the cause and run this again";
        // mounted, purge, dry run -> notes shown, told to run it again
        for (mounted, purge, dry_run, notes, again) in [
            (&["a", "b", "c"][..], true, false, true, false),
            (&["a", "b"][..], true, false, true, true),
            (&["a", "b"][..], true, true, true, false),
            (&["a", "b", "c"][..], false, false, false, false),
        ] {
            let rig = Rig::new();
            let plan = rig.plan();
            let out = rig.run(mounted, &Deleter::default(), purge, dry_run);
            let text = format_deletion(&plan, &out, dry_run);
            assert_eq!(text.contains(NOTES), notes, "{text}");
            assert_eq!(text.contains("Next backup:"), notes, "{text}");
            assert_eq!(text.contains(AGAIN), again, "{text}");
        }
    }

    // --- the gaps the review of eg4j.27 left (bd DAS-Backup-Manager-eg4j.28) ---

    impl Rig {
        /// A second source on `src2`, listing `home`, sent to `subdir`, with
        /// its own snapshot of the same name.
        fn add_source(&mut self, label: &str, subdir: &str) -> PathBuf {
            let mut source = self.config.sources[0].clone();
            source.label = label.into();
            source.volume = self.path("src2").display().to_string();
            source.target_subdirs = vec![subdir.into()];
            self.config.sources.push(source);
            let copy = self.path("src2/.btrbk-snapshots").join(NEW);
            std::fs::create_dir_all(&copy).unwrap();
            copy
        }
    }

    const ALL: [&str; 3] = ["a", "b", "c"];

    #[test]
    fn a_source_sending_elsewhere_since_the_snapshot_was_indexed_is_named() {
        let label = |s: &mut Source| s.label = "renamed".into();
        let subdir = |s: &mut Source| s.target_subdirs = vec!["moved".into()];
        for change in [label as fn(&mut Source), subdir] {
            let mut rig = Rig::new();
            change(&mut rig.config.sources[0]);
            let copy = rig.path("src/.btrbk-snapshots").join(NEW);
            let runner = Deleter::default();
            let out = rig.run(&ALL, &runner, true, false);
            assert!(!out.complete(), "{:?}", out.copies);
            assert!(matches!(result_at(&out, &copy), CopyResult::Skipped(_)));
            assert!(!runner.asked.borrow().contains(&copy));
            assert!(rig.indexed());
            // Deleted by hand, as the report says: the next run finishes.
            std::fs::remove_dir(&copy).unwrap();
            let out = rig.run(&ALL, &runner, true, false);
            assert!(out.complete(), "{:?}", out.copies);
            assert!(!rig.indexed());
        }
    }

    #[test]
    fn forget_names_the_copy_of_a_source_sending_elsewhere_and_is_complete() {
        let mut rig = Rig::new();
        rig.config.sources[0].label = "renamed".into();
        let copy = rig.path("src/.btrbk-snapshots").join(NEW);
        let out = rig.run(&ALL, &Deleter::default(), false, false);
        assert!(matches!(result_at(&out, &copy), CopyResult::Kept(_)));
        assert!(out.complete());
        assert!(copy.exists());
    }

    #[test]
    fn a_source_copy_a_failed_purge_recorded_is_not_lost_to_a_config_change() {
        let mut rig = Rig::new();
        let copy = rig.path("src/.btrbk-snapshots").join(NEW);
        let runner = Deleter {
            refuse: Some("/src/"),
            ..Default::default()
        };
        assert!(!rig.run(&ALL, &runner, true, false).complete());
        // The source is renamed, and another now sends the series where it did.
        rig.config.sources[0].label = "renamed".into();
        rig.add_source("other", "nvme");
        let runner = Deleter::default();
        let out = rig.run(&ALL, &runner, true, false);
        assert!(!out.complete(), "{:?}", out.copies);
        assert!(matches!(result_at(&out, &copy), CopyResult::Skipped(_)));
        assert!(!runner.asked.borrow().contains(&copy));
        assert!(rig.indexed());
    }

    #[test]
    fn another_sources_snapshot_of_the_same_name_does_not_hold_up_a_purge() {
        // Both sources list `home` and were snapshotted in the same run.
        let mut rig = Rig::new();
        let other = rig.add_source("other", "hdd");
        let out = rig.run(&ALL, &Deleter::default(), true, false);
        assert!(out.complete(), "{:?}", out.copies);
        assert!(other.exists());

        // The same when no source lists the series for the directory any
        // more, as long as the index knows the other snapshot by itself.
        let mut rig = Rig::new();
        let other = rig.add_source("other", "hdd");
        let ts = NEW.strip_prefix("home.").unwrap();
        let path = rig.path("a/hdd").join(NEW).display().to_string();
        rig.db.insert_snapshot("home", ts, "hdd", &path).unwrap();
        rig.config.sources[0].subvolumes[0].name = "@else".into();
        std::fs::remove_dir(rig.path("src/.btrbk-snapshots").join(NEW)).unwrap();
        let out = rig.run(&ALL, &Deleter::default(), true, false);
        assert!(out.complete(), "{:?}", out.copies);
        assert!(other.exists());
    }

    #[test]
    fn a_second_source_on_the_same_directory_does_not_stop_the_deletion() {
        let mut rig = Rig::new();
        let mut twin = rig.config.sources[0].clone();
        twin.label = "twin".into();
        rig.config.sources.insert(0, twin);
        let copy = rig.path("src/.btrbk-snapshots").join(NEW);
        let refusing = Deleter {
            refuse: Some("/src/"),
            ..Default::default()
        };
        assert!(!rig.run(&ALL, &refusing, true, false).complete());
        // The row is named by that path now, which both sources have.
        let out = rig.run(&ALL, &Deleter::default(), true, false);
        assert_eq!(result_at(&out, &copy), &CopyResult::Deleted);
        assert!(out.complete());
    }

    #[test]
    fn a_target_not_looked_at_is_named_when_the_index_records_no_copy_there() {
        let rig = Rig::new();
        let plan = rig.plan();
        let recorded = rig.path("c/nvme").join(NEW).display().to_string();
        const SAID: &str = "target c: the target is not mounted";
        // Its recorded copy is listed as SKIPPED: nothing more to say.
        let out = rig.run(&["a", "b"], &Deleter::default(), true, true);
        assert!(!format_deletion(&plan, &out, true).contains(SAID));
        rig.db
            .drop_snapshot_copies(rig.ids[1], &[recorded], None)
            .unwrap();
        let out = rig.run(&["a", "b"], &Deleter::default(), true, true);
        let text = format_deletion(&plan, &out, true);
        assert!(text.contains(SAID), "{text}");
        assert!(!text.contains("target b: "), "{text}");
    }

    #[test]
    fn a_deferral_says_nothing_was_deleted_and_is_json_under_json() {
        let why = "lock held by \"x\" pid 1";
        let text = format_deferred(why, false);
        assert!(text.contains(why) && text.contains("nothing was deleted"));
        let json: serde_json::Value = serde_json::from_str(&format_deferred(why, true)).unwrap();
        assert_eq!(json, serde_json::json!({ "deferred": true, "reason": why }));
    }
}
