//! The installation's own recovery documents (`[recovery_os].local_docs_dir`):
//! lists and tables in them that the configuration and the running system
//! decide, kept current (bd DAS-Backup-Manager-o77b, riwa.1).
//!
//! A document marks a list with two lines of their own:
//!
//! ```text
//! <!-- btrdasd:subvolumes source=<label> under=<path> -->
//! <!-- /btrdasd:subvolumes -->
//! ```
//!
//! and [`refresh_dir`] replaces whatever stands between them with the current,
//! non-retired subvolume entries of that source, sorted, comma-separated.
//! `under=` is optional: with it, only entries directly under that path (one
//! component below it, named by that component); without it, every entry, by
//! its full name. Everything outside a marked block is copied byte for byte.
//!
//! A second kind of block, `btrdasd:subvolume-table volume=<path>
//! [under=<path>] [level=top]`, holds a Markdown table of every entry of every
//! source on that volume, with its live mount point (bd
//! DAS-Backup-Manager-riwa.1): see [`render_table`]. A close marker names its
//! block's kind (`<!-- /btrdasd:subvolume-table -->`). A third,
//! `btrdasd:filesystem volume=<path>`, holds that filesystem's devices,
//! profiles and usage in whole GiB (bd DAS-Backup-Manager-riwa.2): see
//! [`render_filesystem`]. With `target=<label>` in place of `volume=`, it
//! holds a backup target's: read only while the target is mounted at its
//! configured mount point with its configured UUID, never mounted for it, and
//! the block is kept as it stands while it is not. A fourth,
//! `btrdasd:devices` (no attributes), is one table of the disks of every
//! configured source volume and target (bd DAS-Backup-Manager-riwa.3): see
//! [`render_devices`]. It is kept as it stands while any target is not
//! mounted.
//!
//! Fails closed: a file whose markers do not pair (an open with no close, an
//! open inside another, a close with no open), name an unknown attribute or
//! source, or select no entry, is left exactly as it was and named. Markers
//! inside fenced code (```` ``` ```` or `~~~`) are text, never markers, so a
//! guide can show the syntax. Only regular `*.md` files directly in the
//! directory are read; a symlink is refused, never followed.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::btrbk_conf::{resolve_snapshot_names, source_subdir, source_targets};
use crate::config::{Config, Target, TargetRole};
use crate::fsutil::CommandRunner;

/// Every block marker opens with this; the word after it is the block's kind.
const PREFIX: &str = "<!-- btrdasd:";
const CLOSE_PREFIX: &str = "<!-- /btrdasd:";
#[cfg(test)]
const CLOSE: &str = "<!-- /btrdasd:subvolumes -->";
const END: &str = "-->";

/// What a block holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// The names of a source's entries, comma-separated.
    List,
    /// A Markdown table of every entry on a volume (bd DAS-Backup-Manager-riwa.1).
    Table,
    /// A volume's devices, profiles and usage (bd DAS-Backup-Manager-riwa.2).
    Filesystem,
    /// The disks of every configured filesystem (bd DAS-Backup-Manager-riwa.3).
    Devices,
}

impl Kind {
    fn from_word(word: &str) -> Option<Self> {
        match word {
            "subvolumes" => Some(Kind::List),
            "subvolume-table" => Some(Kind::Table),
            "filesystem" => Some(Kind::Filesystem),
            "devices" => Some(Kind::Devices),
            _ => None,
        }
    }
    fn word(self) -> &'static str {
        match self {
            Kind::List => "subvolumes",
            Kind::Table => "subvolume-table",
            Kind::Filesystem => "filesystem",
            Kind::Devices => "devices",
        }
    }
    /// The attributes it takes, the required one first (a filesystem block
    /// requires exactly one of its two).
    fn attributes(self) -> &'static [&'static str] {
        match self {
            Kind::List => &["source", "under"],
            Kind::Table => &["volume", "under", "level"],
            Kind::Filesystem => &["volume", "target"],
            Kind::Devices => &[],
        }
    }
    fn close(self) -> String {
        format!("{CLOSE_PREFIX}{} -->", self.word())
    }
}

/// One btrfs mount, as `findmnt -P` reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mount {
    pub target: String,
    pub uuid: String,
    /// The subvolume path mounted there, from the top of the filesystem.
    pub fsroot: String,
    pub options: String,
}

/// What a probe runs: a command line to its stdout, or why not.
type Runner<'a> = Box<dyn Fn(&[&str]) -> Result<String, String> + 'a>;

/// Whether a target is mounted and is the configured one: `Ok(false)` not
/// mounted, `Err` something else is there or it cannot be told.
type TargetCheck<'a> = Box<dyn Fn(&Target) -> Result<bool, String> + 'a>;

/// The read-only commands a refresh may run, each run at most once and
/// only when a document needs what it prints. The seams: tests answer each
/// command line with fixture text, and say which targets are mounted.
pub struct Probe<'a> {
    run: Runner<'a>,
    target: TargetCheck<'a>,
    /// What was not read, for the caller to say.
    notes: RefCell<BTreeSet<String>>,
    got: RefCell<BTreeMap<Vec<String>, Result<String, String>>>,
}

const FINDMNT: &[&str] = &[
    "findmnt",
    "-P",
    "-t",
    "btrfs",
    "-o",
    "TARGET,UUID,FSROOT,OPTIONS",
];
const LSBLK: &[&str] = &["lsblk", "-P", "-b", "-o", "PATH,SERIAL,PKNAME,MODEL"];

impl<'a> Probe<'a> {
    pub fn new(run: impl Fn(&[&str]) -> Result<String, String> + 'a) -> Self {
        Probe {
            run: Box::new(run),
            target: Box::new(|_| Err("this probe cannot tell whether a target is mounted".into())),
            notes: RefCell::new(BTreeSet::new()),
            got: RefCell::new(BTreeMap::new()),
        }
    }
    /// The same probe, asking `check` whether a target is mounted.
    fn with_target_check(mut self, check: impl Fn(&Target) -> Result<bool, String> + 'a) -> Self {
        self.target = Box::new(check);
        self
    }
    /// The target blocks left as they were because their target is not mounted.
    pub fn notes(&self) -> Vec<String> {
        self.notes.borrow().iter().cloned().collect()
    }
    /// This host, through `runner`: the command's stdout when it exits 0.
    pub fn system(runner: &'a dyn CommandRunner) -> Self {
        Probe::new(move |argv: &[&str]| {
            let out = runner
                .output(Command::new(argv[0]).args(&argv[1..]))
                .map_err(|e| format!("cannot run {}: {e}", argv[0]))?;
            if !out.status.success() {
                return Err(format!(
                    "{} exited {}: {}",
                    argv.join(" "),
                    out.status,
                    String::from_utf8_lossy(&out.stderr).trim()
                ));
            }
            Ok(String::from_utf8_lossy(&out.stdout).into_owned())
        })
        .with_target_check(crate::mount::target_mounted_on_host)
    }
    fn output(&self, argv: &[&str]) -> Result<String, String> {
        let key: Vec<String> = argv.iter().map(|a| a.to_string()).collect();
        if let Some(got) = self.got.borrow().get(&key) {
            return got.clone();
        }
        let got = (self.run)(argv);
        self.got.borrow_mut().insert(key, got.clone());
        got
    }
    /// Every btrfs mount on this host.
    pub(crate) fn mounts(&self) -> Result<Vec<Mount>, String> {
        parse_mounts(&self.output(FINDMNT)?)
    }
}

/// `KEY="value"` pair lines (`findmnt -P`, `lsblk -P`), a value's awkward
/// bytes written `\xHH`; `what` names the command in an error.
fn parse_pairs(what: &str, text: &str) -> Result<Vec<BTreeMap<String, String>>, String> {
    let mut rows = Vec::new();
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        let mut pairs = BTreeMap::new();
        let mut rest = line.trim();
        while !rest.is_empty() {
            let (key, after) = rest
                .split_once("=\"")
                .ok_or_else(|| format!("{what} line {line:?}: not KEY=\"value\" pairs"))?;
            let end = after
                .find('"')
                .ok_or_else(|| format!("{what} line {line:?}: a value never closes"))?;
            pairs.insert(key.trim().to_string(), unescape(&after[..end]));
            rest = after[end + 1..].trim_start();
        }
        rows.push(pairs);
    }
    Ok(rows)
}

/// `findmnt -P` output, one mount a line; a line missing a column is an error.
fn parse_mounts(text: &str) -> Result<Vec<Mount>, String> {
    let mut mounts = Vec::new();
    for mut pairs in parse_pairs("findmnt", text)? {
        let mut take = |k: &str| {
            pairs
                .remove(k)
                .ok_or_else(|| format!("findmnt: a line has no {k}"))
        };
        mounts.push(Mount {
            target: take("TARGET")?,
            uuid: take("UUID")?,
            fsroot: take("FSROOT")?,
            options: take("OPTIONS")?,
        });
    }
    Ok(mounts)
}

/// `\xHH` back to its byte.
fn unescape(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\'
            && b.get(i + 1) == Some(&b'x')
            && let Some(v) = s
                .get(i + 2..i + 4)
                .and_then(|h| u8::from_str_radix(h, 16).ok())
        {
            out.push(v);
            i += 4;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// What one document's refresh found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DocOutcome {
    /// No marked block, or every block already current: not written.
    Current,
    /// Rewritten (or, checking only, would be).
    Updated,
    /// Left as it was, with why.
    Refused(String),
}

/// One document and what its refresh found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocReport {
    pub path: PathBuf,
    pub outcome: DocOutcome,
}

/// The current text for one block: `source`'s non-retired entries.
fn render(config: &Config, source: &str, under: Option<&str>) -> Result<String, String> {
    let src = config
        .sources
        .iter()
        .find(|s| s.label == source)
        .ok_or_else(|| format!("the configuration has no source labelled {source:?}"))?;
    let prefix = under.map(|u| format!("{}/", u.trim_end_matches('/')));
    let mut names: Vec<&str> = src
        .subvolumes
        .iter()
        .filter(|e| e.retired.is_none())
        .filter_map(|e| match &prefix {
            None => Some(e.name.as_str()),
            Some(p) => e
                .name
                .strip_prefix(p.as_str())
                .filter(|rest| !rest.is_empty() && !rest.contains('/')),
        })
        .collect();
    if names.is_empty() {
        return Err(format!(
            "source {source:?}{} selects no entry",
            under.map(|u| format!(" under {u:?}")).unwrap_or_default()
        ));
    }
    names.sort_by_key(|n| (n.to_lowercase(), n.to_string()));
    Ok(names.join(", "))
}

/// An opening marker's kind and attributes (`line` trimmed).
fn marker(line: &str) -> Result<(Kind, BTreeMap<String, String>), String> {
    let inner = line
        .strip_prefix(PREFIX)
        .and_then(|r| r.strip_suffix(END))
        .ok_or_else(|| format!("{line:?}: a marker opens and ends with --> on one line"))?;
    let mut words = inner.split_whitespace();
    let first = words.next().unwrap_or_default();
    let kind = Kind::from_word(first).ok_or_else(|| {
        format!(
            "{line:?}: {first:?} is not a block (subvolumes, subvolume-table, filesystem, devices)"
        )
    })?;
    let allowed = kind.attributes();
    let mut attrs = BTreeMap::new();
    for word in words {
        let (k, v) = word
            .split_once('=')
            .filter(|(_, v)| !v.is_empty())
            .ok_or_else(|| format!("{line:?}: {word:?} is not key=value"))?;
        if !allowed.contains(&k) {
            let names: Vec<String> = allowed.iter().map(|a| format!("{a}=")).collect();
            let takes = if names.is_empty() {
                "it takes none".to_string()
            } else {
                names.join(", ")
            };
            return Err(format!("{line:?}: {k:?} is not an attribute ({takes})"));
        }
        if attrs.insert(k.to_string(), v.to_string()).is_some() {
            return Err(format!("{line:?}: {k:?} given twice"));
        }
    }
    if kind == Kind::Filesystem {
        if attrs.contains_key("volume") == attrs.contains_key("target") {
            return Err(format!("{line:?}: name one of volume= or target="));
        }
    } else if let Some(required) = allowed.first()
        && !attrs.contains_key(*required)
    {
        return Err(format!("{line:?}: no {required}= named"));
    }
    Ok((kind, attrs))
}

/// The current text for one block; `None` keeps what stands there.
fn fill(
    config: &Config,
    kind: Kind,
    attrs: &BTreeMap<String, String>,
    probe: &Probe,
) -> Result<Option<String>, String> {
    let under = attrs.get("under").map(String::as_str);
    if let Some(label) = attrs.get("target") {
        return render_target(config, label, probe);
    }
    match kind {
        Kind::List => render(config, &attrs["source"], under),
        Kind::Table => {
            let top = match attrs.get("level").map(String::as_str) {
                None => false,
                Some("top") => true,
                Some(other) => return Err(format!("level={other:?}: only level=top")),
            };
            render_table(config, &attrs["volume"], under, top, &probe.mounts()?)
        }
        Kind::Filesystem => render_filesystem(config, &attrs["volume"], probe),
        Kind::Devices => return render_devices(config, probe),
    }
    .map(Some)
}

/// What a never-read target block says.
fn not_read(label: &str) -> String {
    format!("[FILL IN: filesystem of target {label}, not read yet]\n")
}

/// A target's `mount_uuid`, and whether that filesystem is mounted at its
/// mount point now; an error when it cannot be told or something else is there.
fn target_state<'t>(target: &'t Target, probe: &Probe) -> Result<(&'t str, bool), String> {
    let label = &target.label;
    let uuid = target
        .mount_uuid
        .as_deref()
        .filter(|u| !u.is_empty())
        .ok_or_else(|| {
            format!("target {label:?} has no mount_uuid, so its filesystem cannot be checked")
        })?;
    let mounted = (probe.target)(target).map_err(|e| format!("target {label:?}: {e}"))?;
    Ok((uuid, mounted))
}

/// A backup target's filesystem block (bd DAS-Backup-Manager-riwa.2): read
/// only while the target is mounted at its configured mount point with its
/// configured `mount_uuid`; nothing is mounted, unmounted or scanned for it.
/// Not mounted: `None`, the block is kept.
fn render_target(config: &Config, label: &str, probe: &Probe) -> Result<Option<String>, String> {
    let target = config
        .targets
        .iter()
        .find(|t| t.label == label)
        .ok_or_else(|| format!("the configuration has no target labelled {label:?}"))?;
    let (uuid, mounted) = target_state(target, probe)?;
    if !mounted {
        probe.notes.borrow_mut().insert(format!(
            "target {label:?} is not mounted: its filesystem blocks are left as they were"
        ));
        return Ok(None);
    }
    let mut out = describe_filesystem(&target.mount, uuid, probe)?;
    out.push_str("Read while the target was mounted; left unchanged while it is not.\n");
    Ok(Some(out))
}

/// What a block's close writes between its markers.
enum Body {
    New(String),
    /// What stands there, or `blank` when nothing does.
    Keep {
        blank: String,
    },
}

/// `text` with every marked block filled from `config` (and, for a table,
/// `mounts`); `Ok(None)` when nothing would change.
pub fn refreshed(config: &Config, text: &str, probe: &Probe) -> Result<Option<String>, String> {
    refreshed_text(config, text, probe, true)
}

/// [`refreshed`] for text that is not the document on disk (a rendered
/// template): a target block is refused, since keeping it would put the
/// template's body over the document's last read figures.
pub(crate) fn refreshed_template(
    config: &Config,
    text: &str,
    probe: &Probe,
) -> Result<Option<String>, String> {
    refreshed_text(config, text, probe, false)
}

fn refreshed_text(
    config: &Config,
    text: &str,
    probe: &Probe,
    targets: bool,
) -> Result<Option<String>, String> {
    let mut out = String::with_capacity(text.len());
    let mut fence: Option<char> = None;
    // While inside a block: the open line's number, its kind, the block's new
    // text and the old text read so far.
    let mut block: Option<(usize, Kind, Body, String)> = None;
    for (i, line) in text.split_inclusive('\n').enumerate() {
        let n = i + 1;
        let t = line.trim();
        if let Some((at, kind, body, old)) = &mut block {
            if t.starts_with(PREFIX) {
                return Err(format!(
                    "line {n}: a marker opens inside another (line {at})"
                ));
            }
            if t.starts_with(CLOSE_PREFIX) {
                if t != kind.close() {
                    return Err(format!(
                        "line {n}: {t:?} closes the block opened on line {at}, which {} closes",
                        kind.close()
                    ));
                }
                match body {
                    Body::New(new) => out.push_str(new),
                    // Never read: a visible blank, never an empty block.
                    Body::Keep { blank } if old.trim().is_empty() => out.push_str(blank),
                    Body::Keep { .. } => out.push_str(old),
                }
                out.push_str(line);
                block = None;
            } else {
                old.push_str(line);
            }
            continue;
        }
        if let Some(f) = fence {
            if t.starts_with(&f.to_string().repeat(3)) {
                fence = None;
            }
            out.push_str(line);
            continue;
        }
        if t.starts_with("```") || t.starts_with("~~~") {
            fence = t.chars().next();
        } else if t.starts_with(PREFIX) {
            let (kind, attrs) = marker(t).map_err(|e| format!("line {n}: {e}"))?;
            if !targets && (attrs.contains_key("target") || kind == Kind::Devices) {
                return Err(format!(
                    "line {n}: a template cannot hold a target= or devices block; put it in a document of your own"
                ));
            }
            let body = fill(config, kind, &attrs, probe).map_err(|e| format!("line {n}: {e}"))?;
            let eol = if line.ends_with("\r\n") { "\r\n" } else { "\n" };
            let ended = |b: String| b.lines().map(|l| format!("{l}{eol}")).collect::<String>();
            let body = match body {
                Some(new) => Body::New(ended(new)),
                None => Body::Keep {
                    blank: ended(match attrs.get("target") {
                        Some(label) => not_read(label),
                        None => "[FILL IN: device inventory, not read yet]\n".into(),
                    }),
                },
            };
            block = Some((n, kind, body, String::new()));
        } else if t.starts_with(CLOSE_PREFIX) {
            return Err(format!("line {n}: a closing marker with no opening one"));
        }
        out.push_str(line);
    }
    if let Some((at, kind, ..)) = block {
        return Err(format!(
            "line {at}: a marker with no closing {}",
            kind.close()
        ));
    }
    Ok((out != text).then_some(out))
}

/// The table for `volume`: every non-retired entry of every source on it,
/// one row each, sorted by name; then the patterns never backed up.
///
/// The mount point comes from `mounts`, matched by the source's filesystem
/// UUID (`device = "UUID=…"`) and the entry's path from the top of the
/// filesystem. An entry not mounted itself sits inside its nearest mounted
/// ancestor, the filesystem's top level last of all. Compression is one line
/// under the table, not a column: btrfs applies `compress=` to the whole
/// filesystem (the first mount's value wins), so a per-subvolume value would
/// say what fstab asks, not what runs. The rest comes from the renderer's own
/// helpers, so the table says what `btrbk.conf` does.
fn render_table(
    config: &Config,
    volume: &str,
    under: Option<&str>,
    top: bool,
    mounts: &[Mount],
) -> Result<String, String> {
    let want = crate::btrbk_conf::normalise_dir(volume);
    let sources: Vec<_> = config
        .sources
        .iter()
        .filter(|s| crate::btrbk_conf::normalise_dir(&s.volume) == want)
        .collect();
    if sources.is_empty() {
        return Err(format!(
            "the configuration has no source on volume {volume:?}"
        ));
    }
    let prefix = under.map(|u| format!("{}/", u.trim_end_matches('/')));
    let mut rows: Vec<(String, String)> = Vec::new();
    let mut compression: Vec<String> = Vec::new();
    for src in sources {
        let uuid = src.device.strip_prefix("UUID=").ok_or_else(|| {
            format!(
                "source {:?}: device {:?} is not UUID=…, so its mounts cannot be told apart",
                src.label, src.device
            )
        })?;
        let on_fs: Vec<&Mount> = mounts.iter().filter(|m| m.uuid == uuid).collect();
        compression.extend(on_fs.iter().map(|m| compression_of(&m.options)));
        let targets = source_targets(config, src);
        let targets = if src.target_labels.is_empty() {
            "all".to_string()
        } else {
            let labels: Vec<&str> = targets.iter().map(|t| t.label.as_str()).collect();
            labels.join(", ")
        };
        let names = resolve_snapshot_names(&src.subvolumes);
        for (e, snap) in src.subvolumes.iter().zip(names) {
            if e.retired.is_some()
                || top && e.name.contains('/')
                || prefix
                    .as_deref()
                    .is_some_and(|p| !e.name.starts_with(p) || e.name.len() == p.len())
            {
                continue;
            }
            let mount =
                placed(&e.name, &on_fs, &src.volume).unwrap_or_else(|| "not mounted".to_string());
            let mut backed = format!("`{}/{snap}.<TS>`", source_subdir(src));
            if e.after_index {
                backed.push_str(", after indexing");
            }
            let row = format!(
                "| `{}` | {} | {} | {backed} | {} |",
                cell(&e.name),
                cell(&mount),
                cell(&src.label),
                cell(&targets)
            );
            rows.push((e.name.clone(), row));
        }
    }
    if rows.is_empty() {
        return Err(format!(
            "volume {volume:?}{} selects no entry",
            under.map(|u| format!(" under {u:?}")).unwrap_or_default()
        ));
    }
    rows.sort_by(|a, b| (a.0.to_lowercase(), &a.0).cmp(&(b.0.to_lowercase(), &b.0)));
    let mut out = String::from(
        "| Subvolume | Mount point | Source | Backed up as | Targets |\n\
         | --- | --- | --- | --- | --- |\n",
    );
    for (_, row) in rows {
        out.push_str(&row);
        out.push('\n');
    }
    compression.sort();
    compression.dedup();
    let compression = if compression.is_empty() {
        "unknown (not mounted)".to_string()
    } else {
        compression.join(", ")
    };
    out.push_str(&format!(
        "\nCompression, for the whole filesystem (its live mount options): {}\n",
        cell(&compression)
    ));
    let mut never = config.exclude_patterns();
    never.sort();
    if !never.is_empty() {
        let quoted: Vec<String> = never.iter().map(|p| format!("`{}`", cell(p))).collect();
        out.push_str(&format!(
            "\nNever backed up (`[subvolumes].exclude` and the built-in exclusions): {}\n",
            quoted.join(", ")
        ));
    }
    Ok(out)
}

/// A volume's devices, profiles and usage, read from `btrfs filesystem show`
/// and `df` on that volume and `lsblk` for each device's disk serial and model.
/// The filesystem must be the one the configuration names for the volume (its
/// sources' `device = "UUID=…"`); anything else is refused, never described.
/// Sizes are whole GiB with no date, so a refresh rewrites the text only when
/// a figure moves (operator, 2026-11-19).
fn render_filesystem(config: &Config, volume: &str, probe: &Probe) -> Result<String, String> {
    let want = crate::btrbk_conf::normalise_dir(volume);
    let mut uuids: Vec<&str> = Vec::new();
    for src in config
        .sources
        .iter()
        .filter(|s| crate::btrbk_conf::normalise_dir(&s.volume) == want)
    {
        let u = src.device.strip_prefix("UUID=").ok_or_else(|| {
            format!(
                "source {:?}: device {:?} is not UUID=…, so the filesystem cannot be checked",
                src.label, src.device
            )
        })?;
        if !uuids.contains(&u) {
            uuids.push(u);
        }
    }
    let uuid = match uuids.as_slice() {
        [] => {
            return Err(format!(
                "the configuration has no source on volume {volume:?}"
            ));
        }
        [u] => *u,
        _ => {
            return Err(format!(
                "the sources on volume {volume:?} name different filesystems: {}",
                uuids.join(", ")
            ));
        }
    };
    describe_filesystem(volume, uuid, probe)
}

/// The label, UUID and devices of the filesystem mounted at `volume`, which
/// must be `uuid`: one `btrfs filesystem show` of that path, which scans
/// nothing.
fn read_filesystem(
    volume: &str,
    uuid: &str,
    probe: &Probe,
) -> Result<(Option<String>, String, Vec<ShowDevice>), String> {
    let show = probe.output(&["btrfs", "filesystem", "show", "--raw", volume])?;
    let (label, found, devices) = parse_show(&show)?;
    if !found.eq_ignore_ascii_case(uuid) {
        return Err(format!(
            "{volume} is filesystem {found}, but the configuration names {uuid}"
        ));
    }
    Ok((label, found, devices))
}

/// What `lsblk` says of every block device.
struct Disks(Vec<BTreeMap<String, String>>);

/// One device's disk, as table cells; `unknown` for what was not read.
struct Disk {
    serial: String,
    model: String,
    partition: bool,
}

impl Disks {
    fn read(probe: &Probe) -> Result<Self, String> {
        parse_pairs("lsblk", &probe.output(LSBLK)?).map(Disks)
    }

    /// The disk behind `path`: a partition takes its disk's serial and model.
    fn of(&self, path: &str) -> Disk {
        let row = |path: &str| {
            self.0
                .iter()
                .find(|b| b.get("PATH").is_some_and(|p| p == path))
        };
        let field = |b: Option<&BTreeMap<String, String>>, k: &str| {
            b.and_then(|b| b.get(k))
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };
        let own = row(path);
        let disk = field(own, "PKNAME").and_then(|k| row(&format!("/dev/{k}")));
        let either = |k: &str| field(own, k).or_else(|| field(disk, k));
        Disk {
            serial: either("SERIAL").map_or("unknown".into(), |s| format!("`{}`", cell(&s))),
            model: cell(&either("MODEL").unwrap_or_else(|| "unknown".into())),
            partition: disk.is_some(),
        }
    }
}

/// The device inventory (bd DAS-Backup-Manager-riwa.3): one row per device of
/// every filesystem the configuration names, source volumes first (a
/// filesystem once, however many sources are on it), then targets. Read only
/// while every target is mounted: otherwise `None`, the block is kept, so a
/// refresh never replaces a read row with an unread one.
fn render_devices(config: &Config, probe: &Probe) -> Result<Option<String>, String> {
    // (uuid, where to read it, source labels)
    let mut volumes: Vec<(&str, &str, Vec<&str>)> = Vec::new();
    for src in &config.sources {
        let uuid = src.device.strip_prefix("UUID=").ok_or_else(|| {
            format!(
                "source {:?}: device {:?} is not UUID=…, so the filesystem cannot be checked",
                src.label, src.device
            )
        })?;
        match volumes.iter_mut().find(|v| v.0 == uuid) {
            Some(v) => v.2.push(&src.label),
            None => volumes.push((uuid, &src.volume, vec![&src.label])),
        }
    }
    let mut targets = Vec::new();
    let mut absent = Vec::new();
    for target in &config.targets {
        let (uuid, mounted) = target_state(target, probe)?;
        if !mounted {
            absent.push(format!("{:?}", target.label));
        }
        let role = match target.role {
            TargetRole::Primary => "primary",
            TargetRole::Mirror => "mirror",
        };
        let used = format!("target {} ({role})", target.label);
        targets.push((uuid, target.mount.as_str(), used));
    }
    if volumes.is_empty() && targets.is_empty() {
        return Err("the configuration names no filesystem".into());
    }
    if !absent.is_empty() {
        probe.notes.borrow_mut().insert(format!(
            "target {} is not mounted: devices blocks are left as they were",
            absent.join(", ")
        ));
        return Ok(None);
    }
    let all = volumes
        .into_iter()
        .map(|(uuid, at, labels)| {
            let s = if labels.len() == 1 { "" } else { "s" };
            (uuid, at, format!("source{s} {}", labels.join(", ")))
        })
        .chain(targets);
    let mut out = String::from(
        "| Filesystem | Used by | devid | Disk serial | Model | Size |\n\
         | --- | --- | --- | --- | --- | --- |\n",
    );
    for (uuid, at, used) in all {
        let (label, found, devices) = read_filesystem(at, uuid, probe)?;
        let disks = Disks::read(probe)?;
        let name = label.map_or(String::new(), |l| format!("`{}` ", cell(&l)));
        for d in &devices {
            let disk = disks.of(&d.path);
            out.push_str(&format!(
                "| {name}`{found}` | {} | {} | {} | {} | {} |\n",
                cell(&used),
                d.devid,
                disk.serial,
                disk.model,
                d.figure(d.size)
            ));
        }
    }
    out.push_str(
        "\nSize is each device's size as btrfs has it (a partition's own, not its disk's), in \
         GiB (2^30 bytes) rounded to the nearest whole GiB. Read while every target was mounted; left unchanged while one is not.\n",
    );
    Ok(Some(out))
}

/// The devices, label and usage of the filesystem mounted at `volume`, which
/// must be `uuid`.
fn describe_filesystem(volume: &str, uuid: &str, probe: &Probe) -> Result<String, String> {
    let (label, found, devices) = read_filesystem(volume, uuid, probe)?;
    let df = probe.output(&["btrfs", "filesystem", "df", "-b", volume])?;
    let disks = Disks::read(probe)?;
    let mut out = String::from(
        "| devid | Disk serial | Model | Device now | Size | Allocated |\n\
         | --- | --- | --- | --- | --- | --- |\n",
    );
    for d in &devices {
        let disk = disks.of(&d.path);
        let now = if disk.partition {
            format!("{} (a partition)", d.path)
        } else {
            d.path.clone()
        };
        out.push_str(&format!(
            "| {} | {} | {} | {} | {} | {} |\n",
            d.devid,
            disk.serial,
            disk.model,
            cell(&now),
            d.figure(d.size),
            d.figure(d.used)
        ));
    }
    out.push_str(&format!(
        "\n{}, filesystem UUID `{found}`, {} device{}.\n\n\
         | Kind | Profile | Used | Allocated |\n| --- | --- | --- | --- |\n",
        label.map_or("No label".into(), |l| format!("Label `{}`", cell(&l))),
        devices.len(),
        if devices.len() == 1 { "" } else { "s" }
    ));
    // Data, Metadata, System, whatever order df prints them in.
    let mut kinds: Vec<(usize, String)> = Vec::new();
    for line in df.lines() {
        let Some((head, rest)) = line.split_once(':') else {
            continue;
        };
        let Some((kind, profile)) = head.split_once(',') else {
            continue;
        };
        let kind = kind.trim();
        let Some(rank) = ["Data", "Metadata", "System"]
            .iter()
            .position(|k| *k == kind)
        else {
            continue;
        };
        let num = |k: &str| -> Result<u64, String> {
            rest.split(',')
                .find_map(|kv| kv.trim().strip_prefix(&format!("{k}=")))
                .and_then(|v| v.trim().parse().ok())
                .ok_or_else(|| format!("btrfs filesystem df line {line:?}: no {k}= in bytes"))
        };
        kinds.push((
            rank,
            format!(
                "| {kind} | {} | {} | {} |\n",
                cell(profile.trim()),
                gib(num("used")?),
                gib(num("total")?)
            ),
        ));
    }
    kinds.sort();
    if kinds.is_empty() {
        return Err(format!(
            "btrfs filesystem df {volume}: no Data, Metadata or System line"
        ));
    }
    for (_, row) in kinds {
        out.push_str(&row);
    }
    out.push_str(
        "\nSizes in GiB (2^30 bytes), rounded to the nearest whole GiB, \
         so the text changes only when a figure moves by one.\n",
    );
    Ok(out)
}

/// One device of `btrfs filesystem show --raw`.
struct ShowDevice {
    devid: u64,
    size: u64,
    used: u64,
    path: String,
}

impl ShowDevice {
    /// One of its sizes; an absent device's 0 is unread, not empty.
    fn figure(&self, bytes: u64) -> String {
        if self.path == "missing" && bytes == 0 {
            "unknown".into()
        } else {
            gib(bytes)
        }
    }
}

/// `btrfs filesystem show --raw`: the label (`none` → `None`), the UUID and
/// the devices; a device line that does not parse is an error.
fn parse_show(text: &str) -> Result<(Option<String>, String, Vec<ShowDevice>), String> {
    let first = text.lines().next().unwrap_or_default();
    let (label, uuid) = first
        .strip_prefix("Label: ")
        .and_then(|r| r.rsplit_once("uuid: "))
        .ok_or_else(|| {
            format!("btrfs filesystem show: first line {first:?} has no label and uuid")
        })?;
    let label = label.trim();
    let label = (label != "none").then(|| label.trim_matches('\'').to_string());
    let mut devices = Vec::new();
    for line in text
        .lines()
        .map(str::trim)
        .filter(|l| l.starts_with("devid "))
    {
        let w: Vec<&str> = line.split_whitespace().collect();
        let at = |k: &str| w.iter().position(|x| *x == k).and_then(|i| w.get(i + 1));
        let n = |k: &str| at(k).and_then(|v| v.parse::<u64>().ok());
        // A degraded filesystem's absent device: `path <missing disk> MISSING`.
        let path = if line.contains("<missing disk>") {
            Some(&"missing")
        } else {
            at("path")
        };
        match (n("devid"), n("size"), n("used"), path) {
            (Some(devid), Some(size), Some(used), Some(path)) => devices.push(ShowDevice {
                devid,
                size,
                used,
                path: path.to_string(),
            }),
            _ => {
                return Err(format!(
                    "btrfs filesystem show: device line {line:?} does not parse"
                ));
            }
        }
    }
    if devices.is_empty() {
        return Err("btrfs filesystem show: no device lines".into());
    }
    Ok((label, uuid.trim().to_string(), devices))
}

/// `bytes` as whole GiB, rounded half up, with thousands separators.
fn gib(bytes: u64) -> String {
    let g = (bytes + (1 << 29)) >> 30;
    let digits = g.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    format!("{out} GiB")
}

/// Where entry `name` is reached: its own mount, else its nearest mounted
/// ancestor's plus the rest of the path, the filesystem's top level last
/// (preferring a mount other than the backup's own `volume`). Several
/// mounts of one subvolume (a bind mount): the shortest path, then the first
/// in byte order, so the choice is the same every run. The top level (`.`)
/// is the volume itself.
fn placed(name: &str, on_fs: &[&Mount], volume: &str) -> Option<String> {
    if name == "." {
        return on_fs
            .iter()
            .any(|m| m.fsroot == "/")
            .then(|| volume.to_string());
    }
    let path = format!("/{name}");
    let inside = |m: &&&Mount| {
        m.fsroot == path || m.fsroot == "/" || path.starts_with(&format!("{}/", m.fsroot))
    };
    let vol = crate::btrbk_conf::normalise_dir(volume);
    let m = on_fs.iter().filter(inside).min_by(|a, b| {
        let rank = |m: &Mount| {
            (
                std::cmp::Reverse(if m.fsroot == "/" { 0 } else { m.fsroot.len() }),
                crate::btrbk_conf::normalise_dir(&m.target) == vol,
                m.target.len(),
                m.target.clone(),
            )
        };
        rank(a).cmp(&rank(b))
    })?;
    if m.fsroot == path {
        return Some(m.target.clone());
    }
    let rest = if m.fsroot == "/" {
        &path[1..]
    } else {
        &path[m.fsroot.len() + 1..]
    };
    Some(if m.target == "/" {
        format!("/{rest}")
    } else {
        format!("{}/{rest}", m.target)
    })
}

/// A mount's compression, from its options: the `compress=` or
/// `compress-force=` value, `nodatacow`, or `none`.
fn compression_of(options: &str) -> String {
    for o in options.split(',') {
        if o == "nodatacow" {
            return "nodatacow".into();
        }
        if let Some(v) = o
            .strip_prefix("compress-force=")
            .or_else(|| o.strip_prefix("compress="))
        {
            return v.to_string();
        }
    }
    "none".into()
}

/// Text safe inside a table cell.
fn cell(s: &str) -> String {
    s.replace('|', "\\|")
}

/// Refresh every regular `*.md` directly in `dir`; with `write` false, only
/// say what would change. A directory that does not exist has no documents.
pub fn refresh_dir(
    config: &Config,
    dir: &Path,
    write: bool,
    probe: &Probe,
) -> Result<Vec<DocReport>, String> {
    refresh_dir_except(config, dir, write, probe, &BTreeSet::new())
}

/// [`refresh_dir`] leaving the named files alone (the rendered guides, which
/// `doc_templates` has just handled).
pub(crate) fn refresh_dir_except(
    config: &Config,
    dir: &Path,
    write: bool,
    probe: &Probe,
    skip: &BTreeSet<String>,
) -> Result<Vec<DocReport>, String> {
    let listing = match fs::read_dir(dir) {
        Ok(l) => l,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("cannot list {}: {e}", dir.display())),
    };
    let mut paths: Vec<PathBuf> = Vec::new();
    for entry in listing {
        let entry = entry.map_err(|e| format!("cannot list {}: {e}", dir.display()))?;
        let path = entry.path();
        let skipped = path
            .file_name()
            .is_some_and(|n| skip.contains(&n.to_string_lossy().into_owned()));
        if path.extension().is_some_and(|x| x == "md") && !skipped {
            paths.push(path);
        }
    }
    paths.sort();
    Ok(paths
        .into_iter()
        .map(|path| {
            let outcome = refresh_one(config, &path, write, probe);
            DocReport { path, outcome }
        })
        .collect())
}

/// The exit status of a refresh: 2 when any document was refused, else 1
/// when checking found one that would change, else 0.
pub fn exit_code(reports: &[DocReport], write: bool) -> i32 {
    if reports
        .iter()
        .any(|r| matches!(r.outcome, DocOutcome::Refused(_)))
    {
        2
    } else if !write && reports.iter().any(|r| r.outcome == DocOutcome::Updated) {
        1
    } else {
        0
    }
}

fn refresh_one(config: &Config, path: &Path, write: bool, probe: &Probe) -> DocOutcome {
    match fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_symlink() => {
            return DocOutcome::Refused("a symlink, never followed".into());
        }
        Ok(m) if !m.is_file() => return DocOutcome::Refused("not a regular file".into()),
        Ok(_) => {}
        Err(e) => return DocOutcome::Refused(format!("cannot read it: {e}")),
    }
    let text = match fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) => return DocOutcome::Refused(format!("cannot read it: {e}")),
    };
    match refreshed(config, &text, probe) {
        Err(why) => DocOutcome::Refused(why),
        Ok(None) => DocOutcome::Current,
        Ok(Some(new)) => match write.then(|| crate::fsutil::write_atomic(path, &new)) {
            Some(Err(e)) => DocOutcome::Refused(format!("cannot write it: {e}")),
            _ => DocOutcome::Updated,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, Retention, Source, SubvolConfig, Target, TargetRole};

    /// A probe a list block must never call.
    fn no_mounts() -> Probe<'static> {
        Probe::new(|argv: &[&str]| panic!("a list runs nothing, not {argv:?}"))
    }

    fn entry(name: &str, retired: Option<&str>) -> SubvolConfig {
        let mut e: SubvolConfig = toml::from_str(&format!("name = {name:?}")).unwrap();
        e.retired = retired.map(str::to_string);
        e
    }

    fn config() -> Config {
        let mut c = Config::default();
        let mut s: Source = toml::from_str(
            "label = \"projects\"\nvolume = \"/srv/vol\"\ndevice = \"/dev/null\"\nsubvolumes = []\n",
        )
        .unwrap();
        s.subvolumes = vec![
            entry("Work", None),
            entry("Work/beta", None),
            entry("Work/Alpha", None),
            entry("Work/gone", Some("2026-01-01")),
            entry("Work/beta/nested", None),
            entry("Other", None),
        ];
        c.sources.push(s);
        c
    }

    const OPEN_LINE: &str = "<!-- btrdasd:subvolumes source=projects under=Work -->";

    fn doc(body: &str) -> String {
        format!("# Title\n\nIntro, kept.\n\n{OPEN_LINE}\n{body}\n{CLOSE}\n\nAfter, kept.\n")
    }

    #[test]
    fn a_block_lists_the_direct_children_not_retired_sorted() {
        let out = refreshed(&config(), &doc("stale, list"), &no_mounts())
            .unwrap()
            .unwrap();
        assert_eq!(out, doc("Alpha, beta"));
    }

    #[test]
    fn without_under_every_entry_by_its_full_name() {
        let text = "<!-- btrdasd:subvolumes source=projects -->\nx\n<!-- /btrdasd:subvolumes -->\n";
        let out = refreshed(&config(), text, &no_mounts()).unwrap().unwrap();
        assert_eq!(
            out,
            "<!-- btrdasd:subvolumes source=projects -->\nOther, Work, Work/Alpha, Work/beta, Work/beta/nested\n<!-- /btrdasd:subvolumes -->\n"
        );
    }

    #[test]
    fn a_current_block_and_a_file_without_markers_are_left_alone() {
        assert_eq!(
            refreshed(&config(), &doc("Alpha, beta"), &no_mounts()).unwrap(),
            None
        );
        assert_eq!(
            refreshed(&config(), "# Nothing marked\n", &no_mounts()).unwrap(),
            None
        );
    }

    #[test]
    fn unpaired_or_unknown_markers_are_refused() {
        let cases = [
            (format!("{OPEN_LINE}\nlist\n"), "no closing"),
            (
                format!("{OPEN_LINE}\n{OPEN_LINE}\n{CLOSE}\n"),
                "inside another",
            ),
            (format!("text\n{CLOSE}\n"), "no opening"),
            (
                format!("<!-- btrdasd:subvolumes source=nope -->\n{CLOSE}\n"),
                "no source",
            ),
            (
                format!("<!-- btrdasd:subvolumes source=projects colour=red -->\n{CLOSE}\n"),
                "colour",
            ),
            (
                format!("<!-- btrdasd:subvolumes under=Work -->\n{CLOSE}\n"),
                "source=",
            ),
            (
                format!("<!-- btrdasd:subvolumes source=projects under=Nowhere -->\n{CLOSE}\n"),
                "no entry",
            ),
        ];
        for (text, want) in cases {
            let err = refreshed(&config(), &text, &no_mounts()).expect_err(&text);
            assert!(err.contains(want), "{text:?}: {err}");
        }
    }

    #[test]
    fn markers_inside_fenced_code_are_text() {
        let text = format!("```text\n{OPEN_LINE}\nexample\n```\n~~~\n{CLOSE}\n~~~\n");
        assert_eq!(refreshed(&config(), &text, &no_mounts()).unwrap(), None);
    }

    #[test]
    fn a_directory_refreshes_its_documents_and_refuses_what_it_cannot_vouch_for() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        fs::write(p.join("stale.md"), doc("old")).unwrap();
        fs::write(p.join("current.md"), doc("Alpha, beta")).unwrap();
        fs::write(p.join("broken.md"), format!("{OPEN_LINE}\nhand-written\n")).unwrap();
        fs::write(p.join("notes.txt"), doc("old")).unwrap();
        std::os::unix::fs::symlink(p.join("stale.md"), p.join("link.md")).unwrap();

        let checked = refresh_dir(&config(), p, false, &no_mounts()).unwrap();
        assert_eq!(
            fs::read_to_string(p.join("stale.md")).unwrap(),
            doc("old"),
            "a check writes nothing"
        );
        let outcome = |r: &[DocReport], n: &str| {
            r.iter()
                .find(|d| d.path == p.join(n))
                .map(|d| d.outcome.clone())
        };
        assert_eq!(outcome(&checked, "stale.md"), Some(DocOutcome::Updated));

        let mtime = |n: &str| fs::metadata(p.join(n)).unwrap().modified().unwrap();
        let current_before = mtime("current.md");
        let done = refresh_dir(&config(), p, true, &no_mounts()).unwrap();
        assert_eq!(outcome(&done, "stale.md"), Some(DocOutcome::Updated));
        assert_eq!(outcome(&done, "current.md"), Some(DocOutcome::Current));
        assert!(matches!(
            outcome(&done, "broken.md"),
            Some(DocOutcome::Refused(_))
        ));
        assert!(
            matches!(outcome(&done, "link.md"), Some(DocOutcome::Refused(w)) if w.contains("symlink"))
        );
        assert_eq!(outcome(&done, "notes.txt"), None, "only *.md");
        assert_eq!(
            fs::read_to_string(p.join("stale.md")).unwrap(),
            doc("Alpha, beta")
        );
        assert_eq!(
            fs::read_to_string(p.join("broken.md")).unwrap(),
            format!("{OPEN_LINE}\nhand-written\n"),
            "a refused file is left byte for byte"
        );
        assert_eq!(
            mtime("current.md"),
            current_before,
            "a current file is not rewritten"
        );
        assert!(
            refresh_dir(&config(), &p.join("absent"), true, &no_mounts())
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            exit_code(&done, true),
            2,
            "a refused document fails the refresh"
        );
    }

    #[test]
    fn a_check_that_would_change_something_exits_1_and_a_write_0() {
        let r = |o| {
            vec![DocReport {
                path: "a.md".into(),
                outcome: o,
            }]
        };
        assert_eq!(exit_code(&r(DocOutcome::Updated), false), 1);
        assert_eq!(exit_code(&r(DocOutcome::Updated), true), 0);
        assert_eq!(exit_code(&r(DocOutcome::Current), false), 0);
        assert_eq!(exit_code(&r(DocOutcome::Refused("x".into())), false), 2);
        assert_eq!(exit_code(&[], false), 0);
    }

    const UUID: &str = "5eed0001-0000-4000-8000-000000000001";

    fn sub(name: &str) -> SubvolConfig {
        SubvolConfig {
            name: name.into(),
            ..Default::default()
        }
    }

    fn source(label: &str, volume: &str, subdirs: &[&str], labels: &[&str]) -> Source {
        Source {
            label: label.into(),
            volume: volume.into(),
            subvolumes: Vec::new(),
            device: format!("UUID={UUID}"),
            snapshot_dir: ".btrbk-snapshots".into(),
            target_subdirs: subdirs.iter().map(|s| s.to_string()).collect(),
            target_labels: labels.iter().map(|s| s.to_string()).collect(),
            static_subvolumes: Vec::new(),
        }
    }

    fn target(label: &str, role: TargetRole) -> Target {
        Target {
            label: label.into(),
            serial: "SERIAL01".into(),
            serials: Vec::new(),
            mount_uuid: None,
            mount: format!("/mnt/{label}"),
            role,
            retention: Retention {
                daily: 7,
                weekly: 0,
                monthly: 0,
                yearly: 0,
            },
            display_name: String::new(),
            esp_partuuid: None,
        }
    }

    /// Two sources on one volume, one on another; nested entries, an
    /// explicit snapshot name, the state pass, a retired entry.
    fn table_config() -> Config {
        let mut c = Config::default();
        c.targets.push(target("big", TargetRole::Primary));
        c.targets.push(target("small", TargetRole::Mirror));
        let mut base = source("base", "/srv/vol", &["base"], &[]);
        let mut home = sub("@home");
        home.snapshot_name = Some("home".into());
        let mut state = sub("@/var/lib/state");
        state.snapshot_name = Some("state".into());
        state.after_index = true;
        let mut gone = sub("@gone");
        gone.retired = Some("2026-01-01".into());
        base.subvolumes = vec![
            sub("@data/inner"),
            home,
            sub("@"),
            state,
            gone,
            sub("@data"),
            sub("@loose"),
        ];
        let mut bulk = source("bulk", "/srv/vol/", &[], &["big"]);
        bulk.subvolumes = vec![sub("@vm")];
        let mut other = source("other", "/srv/elsewhere", &[], &[]);
        other.subvolumes = vec![sub("@x")];
        c.sources = vec![base, bulk, other];
        c.subvolumes.exclude = vec!["@cache".into()];
        c
    }

    /// `findmnt -P` as this fixture's host would print it.
    fn findmnt() -> String {
        let other = "5eed0002-0000-4000-8000-000000000002";
        [
            format!(r#"TARGET="/srv/vol" UUID="{UUID}" FSROOT="/" OPTIONS="rw,compress=zstd:3""#),
            format!(r#"TARGET="/top" UUID="{UUID}" FSROOT="/" OPTIONS="rw,compress=zstd:3""#),
            format!(r#"TARGET="/mnt/bind-home" UUID="{UUID}" FSROOT="/@home" OPTIONS="rw,compress=zstd:1""#),
            format!(r#"TARGET="/" UUID="{UUID}" FSROOT="/@" OPTIONS="rw,noatime,compress=zstd:1,subvol=/@""#),
            format!(r#"TARGET="/home" UUID="{UUID}" FSROOT="/@home" OPTIONS="rw,compress=zstd:1""#),
            format!(r#"TARGET="/data\x20set" UUID="{UUID}" FSROOT="/@data" OPTIONS="rw,nodatacow""#),
            format!(r#"TARGET="/elsewhere/vm" UUID="{other}" FSROOT="/@vm" OPTIONS="rw""#),
        ]
        .join("\n")
            + "\n"
    }

    fn mounts() -> Probe<'static> {
        Probe::new(|argv: &[&str]| {
            assert_eq!(argv, FINDMNT);
            Ok(findmnt())
        })
    }

    const TABLE: &str = "\
| Subvolume | Mount point | Source | Backed up as | Targets |
| --- | --- | --- | --- | --- |
| `@` | / | base | `base/root.<TS>` | all |
| `@/var/lib/state` | /var/lib/state | base | `base/state.<TS>`, after indexing | all |
| `@data` | /data set | base | `base/data.<TS>` | all |
| `@data/inner` | /data set/inner | base | `base/data-inner.<TS>` | all |
| `@home` | /home | base | `base/home.<TS>` | all |
| `@loose` | /top/@loose | base | `base/loose.<TS>` | all |
| `@vm` | /top/@vm | bulk | `bulk/vm.<TS>` | big |

Compression, for the whole filesystem (its live mount options): nodatacow, zstd:1, zstd:3

Never backed up (`[subvolumes].exclude` and the built-in exclusions): `@cache`, `@tmp`, `@var-tmp`
";

    fn table_doc(open: &str, body: &str) -> String {
        format!("Intro.\n\n{open}\n{body}<!-- /btrdasd:subvolume-table -->\nAfter.\n")
    }

    #[test]
    fn a_table_lists_every_entry_on_the_volume_with_its_live_mount() {
        let open = "<!-- btrdasd:subvolume-table volume=/srv/vol -->";
        let out = refreshed(&table_config(), &table_doc(open, "old\n"), &mounts())
            .unwrap()
            .unwrap();
        assert_eq!(out, table_doc(open, TABLE));
        assert_eq!(
            refreshed(&table_config(), &out, &mounts()).unwrap(),
            None,
            "a second refresh changes nothing: the table is byte-stable"
        );
    }

    #[test]
    fn level_top_keeps_only_the_entries_at_the_top_of_the_volume() {
        let open = "<!-- btrdasd:subvolume-table volume=/srv/vol level=top -->";
        let out = refreshed(&table_config(), &table_doc(open, ""), &mounts())
            .unwrap()
            .unwrap();
        let rows: Vec<&str> = out
            .lines()
            .filter(|l| l.starts_with("| `"))
            .map(|l| l.split('|').nth(1).unwrap().trim())
            .collect();
        assert_eq!(rows, ["`@`", "`@data`", "`@home`", "`@loose`", "`@vm`"]);
    }

    #[test]
    fn a_table_is_refused_when_the_mounts_cannot_be_read_or_nothing_matches() {
        let failing = Probe::new(|_: &[&str]| Err("findmnt exited 1: boom".to_string()));
        let open = "<!-- btrdasd:subvolume-table volume=/srv/vol -->";
        let err = refreshed(&table_config(), &table_doc(open, ""), &failing).unwrap_err();
        assert!(err.contains("boom"), "{err}");
        for (open, want) in [
            (
                "<!-- btrdasd:subvolume-table volume=/nowhere -->",
                "no source",
            ),
            ("<!-- btrdasd:subvolume-table source=base -->", "source"),
            (
                "<!-- btrdasd:subvolume-table volume=/srv/vol level=2 -->",
                "level=top",
            ),
        ] {
            let err = refreshed(&table_config(), &table_doc(open, ""), &mounts()).unwrap_err();
            assert!(err.contains(want), "{open}: {err}");
        }
        // Only another filesystem is mounted: nothing here is reached.
        let elsewhere = Probe::new(|_: &[&str]| {
            Ok(r#"TARGET="/elsewhere/vm" UUID="5eed0002-0000-4000-8000-000000000002" FSROOT="/@vm" OPTIONS="rw""#.to_string())
        });
        let open = "<!-- btrdasd:subvolume-table volume=/srv/vol -->";
        let out = refreshed(&table_config(), &table_doc(open, ""), &elsewhere)
            .unwrap()
            .unwrap();
        assert!(out.contains("| `@vm` | not mounted | bulk |"), "{out}");
        assert!(
            out.contains("live mount options): unknown (not mounted)"),
            "{out}"
        );
        let crossed =
            "<!-- btrdasd:subvolume-table volume=/srv/vol -->\n<!-- /btrdasd:subvolumes -->\n";
        let err = refreshed(&table_config(), crossed, &mounts()).unwrap_err();
        assert!(err.contains("closes the block"), "{err}");
    }

    #[test]
    fn findmnt_pairs_parse_and_a_short_line_is_an_error() {
        let m = parse_mounts(&findmnt()).unwrap();
        assert_eq!(m.len(), 7);
        assert_eq!(m[5].target, "/data set");
        assert_eq!(m[3].fsroot, "/@");
        assert!(
            parse_mounts(r#"TARGET="/" UUID="u" FSROOT="/@""#)
                .unwrap_err()
                .contains("OPTIONS")
        );
        assert!(parse_mounts("garbage").is_err());
    }

    fn mount(target: &str, uuid: &str, fsroot: &str) -> Mount {
        Mount {
            target: target.into(),
            uuid: uuid.into(),
            fsroot: fsroot.into(),
            options: "rw".into(),
        }
    }

    #[test]
    fn a_bind_mount_of_a_subdirectory_places_what_lies_inside_it() {
        // FSROOT /@/dir is a directory of subvolume `@`, bound at /mnt/b.
        let top = mount("/top", UUID, "/");
        let bind = mount("/mnt/b", UUID, "/@/dir");
        let on_fs = [&top, &bind];
        // An entry that is the bound directory itself, one inside it, and one
        // beside it (reached only through the top-level mount).
        assert_eq!(
            placed("@/dir", &on_fs, "/srv/vol").as_deref(),
            Some("/mnt/b")
        );
        assert_eq!(
            placed("@/dir/x", &on_fs, "/srv/vol").as_deref(),
            Some("/mnt/b/x")
        );
        assert_eq!(
            placed("@/dirx", &on_fs, "/srv/vol").as_deref(),
            Some("/top/@/dirx"),
            "a name that only starts like the bound directory is not inside it"
        );
    }

    #[test]
    fn a_findmnt_line_with_an_empty_uuid_parses_and_matches_no_source() {
        let text = format!(
            "TARGET=\"/odd\" UUID=\"\" FSROOT=\"/\" OPTIONS=\"rw\"\n{}",
            findmnt()
        );
        let m = parse_mounts(&text).unwrap();
        assert_eq!(m.len(), 8);
        assert_eq!(m[0].uuid, "");
        let probe = Probe::new(move |_: &[&str]| Ok(text.clone()));
        let open = "<!-- btrdasd:subvolume-table volume=/srv/vol -->";
        let out = refreshed(&table_config(), &table_doc(open, ""), &probe)
            .unwrap()
            .unwrap();
        assert_eq!(
            out,
            table_doc(open, TABLE),
            "the empty-UUID mount changes nothing"
        );
    }

    /// `btrfs filesystem show --raw`, `df -b` and `lsblk -P` for the fixture
    /// volume `/srv/vol`: two devices, one a partition of a disk, one a disk.
    fn fs_probe(show_uuid: &'static str) -> Probe<'static> {
        Probe::new(move |argv: &[&str]| match argv {
            ["btrfs", "filesystem", "show", "--raw", "/srv/vol"] => Ok(format!(
                "Label: 'pool'  uuid: {show_uuid}\n\tTotal devices 2 FS bytes used 1\n\
                 \tdevid    1 size 1073741824000 used 536870912000 path /dev/sdx\n\
                 \tdevid    2 size 1099511627776 used 537470912000 path /dev/nvme9n1p2\n"
            )),
            ["btrfs", "filesystem", "df", "-b", "/srv/vol"] => {
                Ok("Data, RAID1: total=1932735283200, used=1932091038106\n\
                 System, RAID1: total=33554432, used=16384\n\
                 Metadata, RAID1: total=4294967296, used=3758096384\n\
                 GlobalReserve, single: total=536870912, used=0\n"
                    .into())
            }
            a if a == LSBLK => Ok(
                r#"PATH="/dev/sdx" SERIAL="SERIAL01" PKNAME="" MODEL="Disk Model A  "
PATH="/dev/nvme9n1" SERIAL="NVMESERIAL01" PKNAME="" MODEL="NVMe Model B"
PATH="/dev/nvme9n1p2" SERIAL="" PKNAME="nvme9n1" MODEL=""
"#
                .into(),
            ),
            other => Err(format!("unexpected {other:?}")),
        })
    }

    const FS: &str = "\
| devid | Disk serial | Model | Device now | Size | Allocated |
| --- | --- | --- | --- | --- | --- |
| 1 | `SERIAL01` | Disk Model A | /dev/sdx | 1,000 GiB | 500 GiB |
| 2 | `NVMESERIAL01` | NVMe Model B | /dev/nvme9n1p2 (a partition) | 1,024 GiB | 501 GiB |

Label `pool`, filesystem UUID `5eed0001-0000-4000-8000-000000000001`, 2 devices.

| Kind | Profile | Used | Allocated |
| --- | --- | --- | --- |
| Data | RAID1 | 1,799 GiB | 1,800 GiB |
| Metadata | RAID1 | 4 GiB | 4 GiB |
| System | RAID1 | 0 GiB | 0 GiB |

Sizes in GiB (2^30 bytes), rounded to the nearest whole GiB, so the text changes only when a figure moves by one.
";

    #[test]
    fn a_filesystem_block_names_its_devices_by_serial_and_its_usage_in_whole_gib() {
        let open = "<!-- btrdasd:filesystem volume=/srv/vol -->";
        let text = format!("{open}\nold\n<!-- /btrdasd:filesystem -->\n");
        let probe = fs_probe(UUID);
        let out = refreshed(&table_config(), &text, &probe).unwrap().unwrap();
        assert_eq!(out, format!("{open}\n{FS}<!-- /btrdasd:filesystem -->\n"));
        assert_eq!(refreshed(&table_config(), &out, &probe).unwrap(), None);
    }

    #[test]
    fn a_filesystem_that_is_not_the_configured_one_is_refused() {
        let open = "<!-- btrdasd:filesystem volume=/srv/vol -->";
        let text = format!("{open}\n<!-- /btrdasd:filesystem -->\n");
        let probe = fs_probe("5eed0009-0000-4000-8000-000000000009");
        let err = refreshed(&table_config(), &text, &probe).unwrap_err();
        assert!(err.contains("5eed0009") && err.contains(UUID), "{err}");
        let failing = Probe::new(|_: &[&str]| Err("btrfs exited 1: not root".to_string()));
        let err = refreshed(&table_config(), &text, &failing).unwrap_err();
        assert!(err.contains("not root"), "{err}");
    }

    #[test]
    fn a_missing_device_of_a_degraded_filesystem_says_so() {
        let show = "Label: none  uuid: 5EED0001-0000-4000-8000-000000000001\n\
                    \tTotal devices 2 FS bytes used 1\n\
                    \tdevid    1 size 1073741824000 used 536870912000 path /dev/sdx\n\
                    \tdevid    2 size 1073741824000 used 536870912000 path <missing disk> MISSING\n";
        let (label, uuid, devices) = parse_show(show).unwrap();
        assert_eq!(label, None);
        assert_eq!(devices[1].path, "missing");
        let probe = Probe::new(move |argv: &[&str]| match argv {
            ["btrfs", "filesystem", "show", ..] => Ok(show.to_string()),
            ["btrfs", "filesystem", "df", ..] => {
                Ok("Data, RAID1: total=1073741824, used=0\n".into())
            }
            _ => Ok(r#"PATH="/dev/sdx" SERIAL="SERIAL01" PKNAME="" MODEL="M""#.into()),
        });
        let text = "<!-- btrdasd:filesystem volume=/srv/vol -->\n<!-- /btrdasd:filesystem -->\n";
        let out = refreshed(&table_config(), text, &probe).unwrap().unwrap();
        assert!(
            out.contains("| 2 | unknown | unknown | missing | 1,000 GiB | 500 GiB |"),
            "{out}"
        );
        assert!(
            uuid.starts_with("5EED"),
            "the case is the tool's; the comparison ignores it"
        );
    }

    const TARGET_UUID: &str = "5eed0002-0000-4000-8000-000000000002";

    /// [`table_config`] with its target `big` identified by UUID.
    fn target_config() -> Config {
        let mut c = table_config();
        c.targets[0].mount_uuid = Some(TARGET_UUID.into());
        c
    }

    fn target_doc(body: &str) -> String {
        format!("<!-- btrdasd:filesystem target=big -->\n{body}<!-- /btrdasd:filesystem -->\n")
    }

    /// A probe for a target that is not mounted: no command may run.
    fn unmounted() -> Probe<'static> {
        no_mounts().with_target_check(|_| Ok(false))
    }

    #[test]
    fn a_target_that_is_not_mounted_keeps_its_figures_and_runs_nothing() {
        let probe = unmounted();
        let text = target_doc("last  read\n\n");
        assert_eq!(refreshed(&target_config(), &text, &probe), Ok(None));
        assert_eq!(probe.notes().len(), 1);
        assert!(probe.notes()[0].contains("not mounted"));
    }

    #[test]
    fn a_target_never_read_is_a_visible_blank_once() {
        let probe = unmounted();
        let out = refreshed(&target_config(), &target_doc(""), &probe)
            .unwrap()
            .unwrap();
        assert_eq!(
            out,
            target_doc("[FILL IN: filesystem of target big, not read yet]\n")
        );
        assert_eq!(refreshed(&target_config(), &out, &probe), Ok(None));
    }

    #[test]
    fn a_mounted_target_is_read_at_its_mount_point() {
        let probe = Probe::new(|argv: &[&str]| match argv {
            ["btrfs", "filesystem", "show", "--raw", "/mnt/big"] => Ok(format!(
                "Label: 'big'  uuid: {TARGET_UUID}\n\
                 \tdevid    1 size 1073741824000 used 536870912000 path /dev/sdx\n"
            )),
            ["btrfs", "filesystem", "df", "-b", "/mnt/big"] => {
                Ok("Data, single: total=2147483648, used=1073741824\n".into())
            }
            a if a == LSBLK => {
                Ok(r#"PATH="/dev/sdx" SERIAL="SERIAL01" PKNAME="" MODEL="M""#.into())
            }
            other => Err(format!("unexpected {other:?}")),
        })
        .with_target_check(|_| Ok(true));
        let out = refreshed(&target_config(), &target_doc("old\n"), &probe)
            .unwrap()
            .unwrap();
        assert!(out.contains("| 1 | `SERIAL01` | M | /dev/sdx | 1,000 GiB | 500 GiB |"));
        assert!(out.contains("| Data | single | 1 GiB | 2 GiB |"), "{out}");
        assert!(!out.contains("old"));
        assert!(probe.notes().is_empty());
    }

    #[test]
    fn a_target_block_that_cannot_be_vouched_for_is_refused() {
        let wrong = no_mounts().with_target_check(|_| Err("has filesystem UUID 'other'".into()));
        let err = refreshed(&target_config(), &target_doc("old\n"), &wrong).unwrap_err();
        assert!(err.contains("UUID 'other'"), "{err}");

        for (open, want) in [
            ("target=nope", "no target labelled"),
            ("target=small", "no mount_uuid"),
            ("target=big volume=/srv/vol", "one of volume= or target="),
        ] {
            let text =
                format!("<!-- btrdasd:filesystem {open} -->\n<!-- /btrdasd:filesystem -->\n");
            let err = refreshed(&target_config(), &text, &no_mounts()).unwrap_err();
            assert!(err.contains(want), "{open}: {err}");
        }

        let err = refreshed_template(&target_config(), &target_doc(""), &unmounted()).unwrap_err();
        assert!(err.contains("template"), "{err}");
    }

    const DEVICES: &str = "<!-- btrdasd:devices -->\n<!-- /btrdasd:devices -->\n";

    /// [`target_config`] with one source volume and one target, `big`.
    fn devices_config() -> Config {
        let mut c = target_config();
        c.sources.truncate(2);
        c.targets.truncate(1);
        c
    }

    /// Answers for the source volume and for the mounted target.
    fn devices_probe() -> Probe<'static> {
        let vol = fs_probe(UUID);
        Probe::new(move |argv: &[&str]| match argv {
            ["btrfs", "filesystem", "show", "--raw", "/mnt/big"] => Ok(format!(
                "Label: none  uuid: {TARGET_UUID}\n\tTotal devices 1 FS bytes used 1\n\
                 \tdevid    1 size 1099511627776 used 0 path /dev/sdy\n"
            )),
            a if a == LSBLK => Ok(format!(
                "{}PATH=\"/dev/sdy\" SERIAL=\"SERIAL02\" PKNAME=\"\" MODEL=\"Disk Model C\"\n",
                vol.output(a)?
            )),
            a => vol.output(a),
        })
        .with_target_check(|_| Ok(true))
    }

    #[test]
    fn a_devices_block_lists_each_configured_filesystem_once() {
        let out = refreshed(&devices_config(), DEVICES, &devices_probe())
            .unwrap()
            .unwrap();
        let expected = format!(
            "<!-- btrdasd:devices -->\n\
             | Filesystem | Used by | devid | Disk serial | Model | Size |\n\
             | --- | --- | --- | --- | --- | --- |\n\
             | `pool` `{UUID}` | sources base, bulk | 1 | `SERIAL01` | Disk Model A | 1,000 GiB |\n\
             | `pool` `{UUID}` | sources base, bulk | 2 | `NVMESERIAL01` | NVMe Model B | 1,024 GiB |\n\
             | `{TARGET_UUID}` | target big (primary) | 1 | `SERIAL02` | Disk Model C | 1,024 GiB |\n\
             \n\
             Size is each device's size as btrfs has it (a partition's own, not its disk's), in GiB (2^30 bytes) rounded to the nearest whole GiB. \
             Read while every target was mounted; left unchanged while one is not.\n\
             <!-- /btrdasd:devices -->\n"
        );
        assert_eq!(out, expected);
        assert_eq!(
            refreshed(&devices_config(), &out, &devices_probe()).unwrap(),
            None
        );
    }

    #[test]
    fn a_devices_block_is_kept_while_any_target_is_not_mounted() {
        let text = "<!-- btrdasd:devices -->\nlast read\n<!-- /btrdasd:devices -->\n";
        let probe = unmounted();
        assert_eq!(refreshed(&devices_config(), text, &probe).unwrap(), None);
        assert!(probe.notes()[0].contains("\"big\""), "{:?}", probe.notes());
        let out = refreshed(&devices_config(), DEVICES, &unmounted())
            .unwrap()
            .unwrap();
        assert!(
            out.contains("[FILL IN: device inventory, not read yet]"),
            "{out}"
        );
    }

    #[test]
    fn a_devices_block_that_cannot_be_vouched_for_is_refused() {
        let refused = |c: &Config, probe: Probe| refreshed(c, DEVICES, &probe).unwrap_err();
        // Another filesystem at a source volume.
        let err = refused(
            &devices_config(),
            fs_probe("5eed0009-0000-4000-8000-000000000009").with_target_check(|_| Ok(true)),
        );
        assert!(err.contains("5eed0009"), "{err}");
        // Something else at a target's mount point.
        let err = refused(
            &devices_config(),
            no_mounts().with_target_check(|_| Err("other filesystem".into())),
        );
        assert!(
            err.contains("\"big\"") && err.contains("other filesystem"),
            "{err}"
        );
        // A target that cannot be identified.
        let mut c = devices_config();
        c.targets[0].mount_uuid = None;
        assert!(refused(&c, unmounted()).contains("mount_uuid"));
        // Sources alone are filesystems to list.
        let mut c = devices_config();
        c.targets.clear();
        let out = refreshed(&c, DEVICES, &devices_probe()).unwrap().unwrap();
        assert!(out.contains("sources base, bulk"), "{out}");
        // Nothing configured, and an attribute it does not take.
        assert!(refused(&Config::default(), unmounted()).contains("no filesystem"));
        let text = "<!-- btrdasd:devices volume=/srv/vol -->\n<!-- /btrdasd:devices -->\n";
        let err = refreshed(&devices_config(), text, &unmounted()).unwrap_err();
        assert!(err.contains("takes none"), "{err}");
        // A rendered template would put its own body over the last reading.
        let err = refreshed_template(&devices_config(), DEVICES, &unmounted()).unwrap_err();
        assert!(err.contains("template"), "{err}");
    }

    #[test]
    fn an_absent_device_of_size_zero_is_not_shown_as_zero() {
        let gone = ShowDevice {
            devid: 2,
            size: 0,
            used: 0,
            path: "missing".into(),
        };
        assert_eq!(gone.figure(gone.size), "unknown");
    }

    #[test]
    fn under_keeps_a_table_to_the_entries_below_that_path() {
        let open = "<!-- btrdasd:subvolume-table volume=/srv/vol under=@data -->";
        let out = refreshed(&table_config(), &table_doc(open, ""), &mounts())
            .unwrap()
            .unwrap();
        let rows: Vec<&str> = out.lines().filter(|l| l.starts_with("| `")).collect();
        assert_eq!(
            rows,
            ["| `@data/inner` | /data set/inner | base | `base/data-inner.<TS>` | all |"]
        );
    }

    #[test]
    fn a_refusal_names_the_line_the_marker_is_on() {
        let text = "one\ntwo\n<!-- btrdasd:subvolumes source=nope -->\n";
        let err = refreshed(&config(), text, &no_mounts()).unwrap_err();
        assert!(err.starts_with("line 3:"), "{err}");
    }

    #[test]
    fn a_documents_path_that_is_no_directory_is_an_error_not_an_empty_one() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("docs");
        fs::write(&file, "").unwrap();
        let err = refresh_dir(&config(), &file, false, &no_mounts()).unwrap_err();
        assert!(err.contains("cannot list"), "{err}");
    }

    #[test]
    fn a_directory_named_like_a_document_is_refused_as_not_a_regular_file() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("x.md")).unwrap();
        let done = refresh_dir(&config(), dir.path(), true, &no_mounts()).unwrap();
        assert_eq!(
            done[0].outcome,
            DocOutcome::Refused("not a regular file".into())
        );
    }

    /// The name fits, the temporary file's longer one does not: a write that
    /// fails for root too.
    #[test]
    fn a_document_that_cannot_be_written_is_refused_not_reported_updated() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(format!("{}.md", "a".repeat(250)));
        fs::write(&path, doc("old")).unwrap();
        let done = refresh_dir(&config(), dir.path(), true, &no_mounts()).unwrap();
        assert!(
            matches!(&done[0].outcome, DocOutcome::Refused(w) if w.starts_with("cannot write it")),
            "{done:?}"
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), doc("old"));
    }

    /// Answers every command with one exit status and fixed output.
    struct Exits(i32);

    impl CommandRunner for Exits {
        fn output(&self, _: &mut Command) -> std::io::Result<std::process::Output> {
            use std::os::unix::process::ExitStatusExt;
            Ok(std::process::Output {
                status: std::process::ExitStatus::from_raw(self.0 << 8),
                stdout: findmnt().into_bytes(),
                stderr: b"boom".to_vec(),
            })
        }
        fn stream(
            &self,
            _: &mut Command,
            _: &mut dyn FnMut(&str),
        ) -> std::io::Result<std::process::Output> {
            unreachable!("a probe only captures output")
        }
        fn pipe(
            &self,
            _: &mut Command,
            _: &mut Command,
        ) -> std::io::Result<crate::fsutil::PipeOutput> {
            unreachable!("a probe only captures output")
        }
    }

    #[test]
    fn the_host_probe_takes_output_only_from_a_command_that_succeeded() {
        assert_eq!(Probe::system(&Exits(0)).mounts().unwrap().len(), 7);
        let err = Probe::system(&Exits(1)).mounts().unwrap_err();
        assert!(err.contains("findmnt") && err.contains("boom"), "{err}");
    }

    #[test]
    fn the_top_level_entry_is_the_volume_only_while_the_top_level_is_mounted() {
        let top = mount("/top", UUID, "/");
        let sub = mount("/", UUID, "/@");
        assert_eq!(
            placed(".", &[&sub, &top], "/srv/vol").as_deref(),
            Some("/srv/vol")
        );
        assert_eq!(placed(".", &[&sub], "/srv/vol"), None);
    }

    #[test]
    fn another_volumes_source_has_no_say_in_a_filesystem_block() {
        let mut c = table_config();
        c.sources[2].device = "UUID=5eed0002-0000-4000-8000-000000000002".into();
        let open = "<!-- btrdasd:filesystem volume=/srv/vol -->";
        let text = format!("{open}\n<!-- /btrdasd:filesystem -->\n");
        let out = refreshed(&c, &text, &fs_probe(UUID)).unwrap().unwrap();
        assert_eq!(out, format!("{open}\n{FS}<!-- /btrdasd:filesystem -->\n"));
    }

    #[test]
    fn a_filesystem_block_for_a_volume_with_no_source_says_so() {
        let text = "<!-- btrdasd:filesystem volume=/nowhere -->\n<!-- /btrdasd:filesystem -->\n";
        let err = refreshed(&table_config(), text, &no_mounts()).unwrap_err();
        assert!(err.contains("no source on volume"), "{err}");
    }
}
