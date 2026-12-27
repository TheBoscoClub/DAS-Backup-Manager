//! What the image itself says boot puts under `/run` (bd DAS-Backup-Manager-3nb).
//!
//! `/run` is a tmpfs: empty at rest, so what is read from the disk's copy of
//! it is never what boot sees there, and a path under it is unknown. But the
//! image declares part of what its boot creates there — `tmpfiles.d(5)`:
//! `d /run/initramfs`, `f+ /run/initramfs/mkinitcpio-shutdown.conf … HOOKS=(…)`
//! — and a path it declares is read as the file or directory that line
//! makes, as if the image held it.
//!
//! This rests on the limit the module already declares for what a running
//! system puts in place: a path declared here is still unknown to anything
//! that writes it besides `systemd-tmpfiles` (a service, the initramfs, a
//! `/run/tmpfiles.d` the booted system fills); this reads the image's
//! declaration alone. Everything below is the other direction: a path is
//! declared only when nothing in the image could make it anything else.
//!
//! A path is declared when all of these hold:
//!
//! - every `*.conf` of `etc/tmpfiles.d`, `usr/local/lib/tmpfiles.d` and
//!   `usr/lib/tmpfiles.d` was read (a name in a higher directory replaces the
//!   same name in a lower one; one masked by a link to `/dev/null`, or empty,
//!   is gone); one that cannot be read, a directory that is no directory, or
//!   a line about `/run` that cannot be parsed, declares nothing at all;
//! - exactly one line names it, of type `f`, `f+` (a file, its argument the
//!   content) or `d` (a directory), with at most the modifiers `+`, `-` and
//!   `!`; a file may have one `w+` line besides, its text appended;
//! - no line of another type names a parent of it, and no line with a glob
//!   matches it or a parent;
//! - no `%` specifier is in its line (`%t` is `/run`), no `..` in a path, no
//!   backslash in a field before the argument (systemd decodes C escapes in
//!   every field, so a path may be `/\x72un/…`), and the content has only
//!   escapes this reads (`\n`, `\t`, `\r`, `\\`, `\xNN`, octal) and no quote;
//! - no line could reach another path of `/run` through a link: none is at
//!   or under the path of an `L` line there, nor of a `C` one, whose tree may
//!   hold a link ([`through_a_link`]) — systemd's own links under `/run`
//!   have no such line, and its `L /var/run ../run` is the link this reads
//!   already ([`leads_where_read`]; bd DAS-Backup-Manager-eg4j.23); and none
//!   of any type elsewhere ([`outside_is_plain`]) has a parent that
//!   is a link the image makes (`L`, a glob counts), one in a tree another
//!   line copies there (`C`, unless that tree is here and holds no link; bd
//!   DAS-Backup-Manager-eg4j.35) or one on its disk (each
//!   name a glob may stand for is looked at), or under `/proc`
//!   (`/proc/self/root/run`) but `/proc/sys`; a line that writes (`f`, `F`,
//!   `w`, `C`) also when its own name is such a link or it is under `/dev`.
//!   `/sys` and `/proc/sys` are exempt; any other declares nothing. Nor may a
//!   path outside `/run` hold a `%` specifier ([`specifiers_stay_where_written`]):
//!   `%t` is `/run`, so `/etc%t/job` is `/etc/run/job`; only the machine and
//!   boot ids `%m` and `%b`, one name each, are read, as a glob, and only where
//!   the path cannot begin a run directory (`/var/%m/…` declares nothing).
//!
//! `/var/run` and `/var/lock` are read as `/run` and `/run/lock` (Arch's
//! `filesystem` links them there).

use std::collections::BTreeMap;
use std::path::Path;

use super::{
    Entry as OnDisk, FileRead, Listing, MountFlags, Mounts, Steps, entry_at, list_dir, read_file,
    shadowed,
};

/// Where tmpfiles.d is read, highest precedence first (`tmpfiles.d(5)`,
/// less `/run/tmpfiles.d`, which is empty at rest).
const DIRS: [&str; 3] = [
    "etc/tmpfiles.d",
    "usr/local/lib/tmpfiles.d",
    "usr/lib/tmpfiles.d",
];

/// What a declared path is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Entry {
    /// A directory (`d`); what is in it is not declared.
    Dir,
    /// A regular file (`f`, `f+`) with this content.
    File(String),
}

/// One line of a tmpfiles.d file about a path under `/run`.
#[derive(Debug)]
struct Line {
    /// The type letter, `+` etc. taken off.
    kind: char,
    /// Its other modifiers (`+`, `-`, `!`, `=`, `~`, `^`).
    modifiers: String,
    /// Absolute, simplified, `/var/run` read as `/run`.
    path: String,
    /// The last field, as written.
    argument: Option<String>,
}

/// A line outside `/run`: its path may lead into it through a link
/// ([`outside_is_plain`]).
#[derive(Debug)]
struct Outside {
    /// Its type letter.
    kind: char,
    /// Absolute, simplified; a glob's characters as written.
    path: String,
    /// The last field, as written: what a `C` line copies.
    argument: Option<String>,
}

/// The lines of an image's tmpfiles.d that touch `/run`.
#[derive(Debug)]
pub(super) struct Declared {
    lines: Vec<Line>,
    /// What the reading of these files may still take: each lookup of a
    /// declared path takes a step per line.
    steps: Steps,
}

/// What reading the image's tmpfiles.d gave: lines, or why none can be
/// trusted.
#[derive(Debug)]
pub(super) enum Declarations {
    Read(Declared),
    /// A file or directory that could not be read, or a line that could not
    /// be parsed: nothing is declared.
    Unread,
    /// They take more than this many steps to read (bd
    /// DAS-Backup-Manager-eg4j.38): nothing is declared.
    Spent(usize),
}

impl Declarations {
    /// The budget, when it ran out while they were read or looked in.
    pub(super) fn spent(&self) -> Option<usize> {
        match self {
            Declarations::Read(declared) => declared.steps.spent().then_some(declared.steps.most),
            Declarations::Spent(most) => Some(*most),
            Declarations::Unread => None,
        }
    }

    /// What the image declares at `rel` (root-relative, `run/…`), if it can be
    /// told.
    pub(super) fn entry(&self, rel: &str) -> Option<Entry> {
        match self {
            Declarations::Read(declared) => declared.entry(rel),
            Declarations::Unread | Declarations::Spent(_) => None,
        }
    }
}

/// The image's tmpfiles.d lines about `/run`: each `*.conf`, a higher
/// directory's replacing the same name in a lower one. Reading them takes at
/// most `most` steps: a name looked at on disk, or a path compared (more for
/// long ones) — their own budget, so that what the units run is read in full
/// whatever these hold.
pub(super) fn read_declarations(
    root: &Path,
    probe: MountFlags,
    mounts: &Mounts,
    most: usize,
) -> Declarations {
    let mut files: BTreeMap<String, String> = BTreeMap::new();
    for dir in DIRS {
        match list_dir(root, dir) {
            Listing::Absent => {}
            Listing::Unreadable(_) => return Declarations::Unread,
            Listing::Names(names) => {
                for name in names.into_iter().filter(|n| n.ends_with(".conf")) {
                    files.entry(name.clone()).or_insert(format!("{dir}/{name}"));
                }
            }
        }
    }
    let mut lines = Vec::new();
    let mut outside = Vec::new();
    for rel in files.values() {
        match read_file(root, rel, probe, Some(mounts)) {
            FileRead::Text(text) => match parse(&text) {
                Ok((found, more)) => {
                    lines.extend(found);
                    outside.extend(more);
                }
                Err(_) => return Declarations::Unread,
            },
            // Masked, empty, or no regular file: systemd reads none of it.
            FileRead::Nothing | FileRead::NotFile => {}
            FileRead::Unread(_) | FileRead::Unknown(_) => return Declarations::Unread,
        }
    }
    let steps = Steps::new(most);
    let refused =
        through_a_link(&lines, &steps) || !outside_is_plain(root, &outside, mounts, &steps);
    if steps.spent() {
        return Declarations::Spent(most);
    }
    if refused {
        return Declarations::Unread;
    }
    Declarations::Read(Declared { lines, steps })
}

/// The steps one comparison of two paths takes: one, and more for long ones,
/// which may cost their lengths multiplied.
fn compare_cost(a: &str, b: &str) -> usize {
    1 + a.len() * b.len() / 4096
}

/// Whether a line under `/run` is, or may be (a glob), at or under the path
/// of another that makes a link there (`L`) or copies a tree that may hold
/// one (`C`): it would land where the link leads.
///
/// Past the budget the answer is yes.
fn through_a_link(lines: &[Line], steps: &Steps) -> bool {
    lines
        .iter()
        .enumerate()
        .filter(|(_, l)| matches!(l.kind, 'L' | 'C'))
        .any(|(i, link)| {
            let names = [link.path.clone(), alias(&link.path)];
            let through = |line: &Line| {
                parents(&line.path).any(|at| {
                    names.iter().any(|name| {
                        !steps.take(compare_cost(name, at))
                            || may_match(name, at)
                            || may_match(at, name)
                    })
                })
            };
            lines
                .iter()
                .enumerate()
                .any(|(j, line)| i != j && through(line))
        })
}

/// `path` and each directory above it but `/`.
fn parents(path: &str) -> impl Iterator<Item = &str> {
    std::iter::successors(Some(path), |at| {
        at.rsplit_once('/')
            .map(|(up, _)| up)
            .filter(|up| !up.is_empty())
    })
}

/// `path`, under `/run`, by its name through the link that leads there.
fn alias(path: &str) -> String {
    match path.strip_prefix("/run/lock") {
        Some(rest) => format!("/var/lock{rest}"),
        None => format!("/var{path}"),
    }
}

/// Whether a link made at `path` leads to `target` as [`under_run`] takes it
/// to: `/var/run` to `/run`, `/var/lock` to `/run/lock`.
fn leads_where_read(path: &str, target: Option<&str>) -> bool {
    matches!(
        (path, target),
        ("/var/run", Some("../run" | "/run")) | ("/var/lock", Some("../run/lock" | "/run/lock"))
    )
}

/// Whether no line outside `/run` can reach into it through a link: a file
/// made (`f`, `f+`, `F`), written (`w`), copied (`C`) or anything else made
/// under a parent that is a link lands where the link leads. A line is plain
/// when its path is under `/sys` or `/proc/sys` (never links into `/run`), or
/// all of these hold:
///
/// - it is not under `/proc` (`/proc/self/root/run`), nor, for a line that
///   writes (`f`, `F`, `w`, `C`), under `/dev` (`/dev/fd`);
/// - no link the image makes (`L`, a glob counts) is a parent of it, or for
///   a line that writes, it;
/// - nor does it have such a place at or under the path of another line that
///   copies a tree (`C`), unless that tree holds no link
///   ([`copies_no_link`]; bd DAS-Backup-Manager-eg4j.35);
/// - on the image's disk no parent is a link (each name a glob may stand for
///   is looked at), nor, for a line that writes, it, unless it ends in a
///   glob: the names that glob matches are not followed.
///
/// Past the budget the answer is no.
fn outside_is_plain(root: &Path, outside: &[Outside], mounts: &Mounts, steps: &Steps) -> bool {
    let links: Vec<(usize, &Outside)> = outside
        .iter()
        .enumerate()
        .filter(|(_, o)| matches!(o.kind, 'L' | 'C'))
        .collect();
    // Each copied tree is looked at once, and only when a line needs it.
    let mut plain: BTreeMap<usize, bool> = BTreeMap::new();
    for (own, line) in outside.iter().enumerate() {
        let path = line.path.as_str();
        if !steps.take(1) {
            return false;
        }
        if ["/sys/", "/proc/sys/"]
            .iter()
            .any(|dir| path.starts_with(dir))
        {
            continue;
        }
        let writes = matches!(line.kind, 'f' | 'F' | 'w' | 'C');
        if under(path, "/proc") || (writes && under(path, "/dev")) {
            return false;
        }
        let (parent, name) = path.rsplit_once('/').unwrap_or(("", path));
        let mut at = if writes { path } else { parent };
        while !at.is_empty() {
            for (i, link) in &links {
                // Either may be the glob. A copy is no link on its own way.
                if !steps.take(compare_cost(&link.path, at)) {
                    return false;
                }
                if (link.kind == 'C' && *i == own)
                    || !(may_match(&link.path, at) || may_match(at, &link.path))
                {
                    continue;
                }
                let no_link = link.kind == 'C'
                    && *plain
                        .entry(*i)
                        .or_insert_with(|| copies_no_link(root, link, mounts, steps));
                if !no_link {
                    return false;
                }
            }
            at = at.rsplit_once('/').map_or("", |(up, _)| up);
        }
        if parent_is_link(root, parent, steps) {
            return false;
        }
        if writes && !has_glob(name) && is_link(root, path) {
            return false;
        }
    }
    true
}

/// Whether what the `C` line `copy` copies surely holds no link: a file, or a
/// directory of files and directories, read here whole (at most [`MAX_NAMES`]
/// of them) and as boot sees it ([`shadowed`]). Its source is its argument,
/// else its own path under `/usr/share/factory` (`tmpfiles.d(5)`). One with a
/// specifier or an escape in it, or that is not here, may hold one.
fn copies_no_link(root: &Path, copy: &Outside, mounts: &Mounts, steps: &Steps) -> bool {
    let source = match copy.argument.as_deref() {
        Some(named) => named.to_string(),
        None => format!("/usr/share/factory{}", copy.path),
    };
    if source.contains(['%', '\\', '"', '\'']) {
        return false;
    }
    let Some(source) = simplify(&source) else {
        return false;
    };
    let mut left = MAX_NAMES;
    let mut todo = vec![source.trim_start_matches('/').to_string()];
    while let Some(rel) = todo.pop() {
        if !steps.take(1) || shadowed(Some(mounts), &rel).is_some() {
            return false;
        }
        match entry_at(root, &rel) {
            OnDisk::File => {}
            OnDisk::Dir => {
                let Listing::Names(names) = list_dir(root, &rel) else {
                    return false;
                };
                if names.len() > left {
                    return false;
                }
                left -= names.len();
                todo.extend(names.into_iter().map(|name| format!("{rel}/{name}")));
            }
            OnDisk::Symlink(_) | OnDisk::Other | OnDisk::Absent | OnDisk::Unreadable(_) => {
                return false;
            }
        }
    }
    true
}

/// Whether the entry at `path` (no glob) is a link, or cannot be told.
fn is_link(root: &Path, path: &str) -> bool {
    matches!(
        entry_at(root, path.trim_start_matches('/')),
        OnDisk::Symlink(_) | OnDisk::Unreadable(_)
    )
}

/// How many names a glob in a parent may stand for before this gives up.
const MAX_NAMES: usize = 4096;
/// `PATH_MAX`, its ending zero included: no path the kernel takes is longer,
/// and each parent of one is looked at (bd DAS-Backup-Manager-eg4j.36).
const MAX_PATH: usize = 4096;

/// Whether `parent`, a directory path (a glob in any name), or a directory on
/// its way is a link on the image's disk, or cannot be told: each name a glob
/// matches on disk is looked at.
fn parent_is_link(root: &Path, parent: &str, steps: &Steps) -> bool {
    let mut layer = vec![String::new()];
    for part in parent.split('/').filter(|p| !p.is_empty()) {
        let mut next = Vec::new();
        for base in &layer {
            if has_glob(part) {
                match list_dir(root, base) {
                    Listing::Absent => {}
                    Listing::Unreadable(_) => return true,
                    Listing::Names(names) => next.extend(
                        names
                            .into_iter()
                            .filter(|name| {
                                steps.take(compare_cost(part, name)) && may_match(part, name)
                            })
                            .map(|name| format!("{base}/{name}").trim_start_matches('/').into()),
                    ),
                }
            } else {
                next.push(format!("{base}/{part}").trim_start_matches('/').to_string());
            }
        }
        if next.len() > MAX_NAMES
            || next.iter().any(|rel| !steps.take(1) || is_link(root, rel))
            || steps.spent()
        {
            return true;
        }
        layer = next;
    }
    false
}

/// Whether `path` is `dir` or under it.
fn under(path: &str, dir: &str) -> bool {
    path.strip_prefix(dir)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// `/run` as one path: `/var/run` and `/var/lock` lead there. `None` when the
/// path is not under it. A glob's text before its first glob character
/// counts as a path that may be.
fn under_run(path: &str) -> Option<String> {
    let mapped = if let Some(rest) = path.strip_prefix("/var/run") {
        format!("/run{rest}")
    } else if let Some(rest) = path.strip_prefix("/var/lock") {
        format!("/run/lock{rest}")
    } else {
        path.to_string()
    };
    let inside = mapped == "/run" || mapped.starts_with("/run/");
    // A glob can start short of /run (`/r*`, `/*/x`): its prefix before the
    // first glob character is then a start of "/run/…".
    let prefix = mapped.split(['*', '?', '[']).next().unwrap_or_default();
    let may = has_glob(&mapped)
        && ["/run/", "/var/run/", "/var/lock/"]
            .iter()
            .any(|dir| dir.starts_with(prefix));
    (inside || may).then_some(mapped)
}

/// Whether `path` has a glob character.
fn has_glob(path: &str) -> bool {
    path.contains(['*', '?', '[', '\\'])
}

/// The lines of one file that touch `/run`, and those elsewhere; an error when a line cannot be told (a backslash in a
/// field: systemd decodes C escapes in every field, so it may be any path,
/// `/run` included).
fn parse(text: &str) -> Result<(Vec<Line>, Vec<Outside>), String> {
    let mut found = Vec::new();
    let mut outside = Vec::new();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        let fields = split_fields(line);
        // `%t` and its kin may stand for /run: a line that starts a path with
        // one is any path.
        if let Some(Some(path)) = fields.as_ref().map(|f| f.get(1))
            && path.starts_with('%')
        {
            return Err(format!("{line}: a specifier at the start of a path"));
        }
        let Some(fields) = fields else {
            return Err(format!("{line}: not readable as a line"));
        };
        // A line with no path names nothing.
        let (Some(kind), Some(path)) = (fields.first(), fields.get(1)) else {
            continue;
        };
        if path.split('/').any(|part| part == "..") {
            // `..` can lead into /run from anywhere.
            return Err(format!("{line}: a path with `..` in it"));
        }
        if !specifiers_stay_where_written(path) {
            // `/etc%t/job` is `/etc/run/job`: a value with a slash in it joins names the
            // widened glob never looks at.
            return Err(format!("{line}: a specifier outside /run"));
        }
        let path = widen_specifiers(path);
        let Some(simple) = simplify(&path) else {
            continue;
        };
        let mut letters = kind.chars();
        let Some(base) = letters.next() else {
            continue;
        };
        if simple.len() >= MAX_PATH {
            return Err(format!(
                "a path of {} bytes, more than any path has",
                simple.len()
            ));
        }
        // `-` leaves a field unset.
        let argument = fields.get(6).filter(|a| a.as_str() != "-").cloned();
        let Some(path) = under_run(&simple) else {
            outside.push(Outside {
                kind: base,
                path: simple,
                argument,
            });
            continue;
        };
        if specifier_outside_run(fields[1].as_str()) {
            // `/var/%m/a/job` may begin like /run, and the id's name on disk may be a link
            // there: the glob it is read as never matches what it reaches.
            return Err(format!("{line}: a specifier where /run may begin"));
        }
        if base == 'L' && leads_where_read(&simple, argument.as_deref()) {
            continue;
        }
        found.push(Line {
            kind: base,
            modifiers: letters.collect(),
            path,
            argument,
        });
    }
    Ok((found, outside))
}

/// The specifiers whose value is one name, never a slash in it: the machine and
/// boot ids, 32 hex digits each (`machine-id(5)`, `random(4)`). Stock systemd
/// writes them outside `/run` (`/var/log/journal/%m`, `/tmp/systemd-private-%b-*`).
const ONE_NAME_SPECIFIERS: [char; 2] = ['m', 'b'];

/// Whether every `%` specifier in `path`, as written, stays inside the name it
/// is written in, or the path is under `/run` before its first one. Any other
/// (`%t` is `/run`, `%h` `/root`, `%S` `/var/lib`, `%%`, one this does not know)
/// may stand for names that lead anywhere, `/run` included.
fn specifiers_stay_where_written(path: &str) -> bool {
    if !specifier_outside_run(path) {
        return true;
    }
    let mut chars = path.chars();
    while let Some(c) = chars.next() {
        if c == '%'
            && !chars
                .next()
                .is_some_and(|s| ONE_NAME_SPECIFIERS.contains(&s))
        {
            return false;
        }
    }
    true
}

/// Whether `path`, as written, has a `%` specifier and is not under `/run`
/// (`/var/run`, `/var/lock`) before its first one: what it stands for is
/// read only as a name outside `/run`, never as one that may lead into it.
fn specifier_outside_run(path: &str) -> bool {
    path.split_once('%').is_some_and(|(before, _)| {
        !["/run/", "/var/run/", "/var/lock/"]
            .iter()
            .any(|dir| before.starts_with(dir))
    })
}

/// `path` with each specifier (`%b`, `%H`...) made a glob's `*`: whatever it
/// stands for, it is some text, and the path may be any that has some there.
fn widen_specifiers(path: &str) -> String {
    let mut out = String::new();
    let mut chars = path.chars();
    while let Some(c) = chars.next() {
        if c == '%' {
            chars.next();
            out.push('*');
        } else {
            out.push(c);
        }
    }
    out
}

/// `path` without a trailing slash, doubled slashes or `.` components; `None`
/// when it is not absolute.
fn simplify(path: &str) -> Option<String> {
    if !path.starts_with('/') {
        return None;
    }
    let parts: Vec<&str> = path
        .split('/')
        .filter(|p| !p.is_empty() && *p != ".")
        .collect();
    Some(format!("/{}", parts.join("/")))
}

/// The first six whitespace-separated fields of a line, a quote grouping a
/// field, then the rest of the line as the seventh (`tmpfiles.d(5)`: the
/// argument is the rest of the line). `None` when a quote or escape in a
/// field is one this does not read.
fn split_fields(line: &str) -> Option<Vec<String>> {
    let mut fields = Vec::new();
    let mut rest = line.trim_start();
    while fields.len() < 6 && !rest.is_empty() {
        let mut field = String::new();
        let mut quote: Option<char> = None;
        let mut end = rest.len();
        for (i, c) in rest.char_indices() {
            match (quote, c) {
                (_, '\\') => return None,
                (None, '"' | '\'') => quote = Some(c),
                (Some(q), c) if c == q => quote = None,
                (None, c) if c.is_whitespace() => {
                    end = i;
                    break;
                }
                _ => field.push(c),
            }
        }
        if quote.is_some() {
            return None;
        }
        fields.push(field);
        rest = rest[end..].trim_start();
    }
    if !rest.is_empty() {
        fields.push(rest.trim_end().to_string());
    }
    Some(fields)
}

/// Whether `pattern` may match `text`: `*` any run of characters, `?` and a
/// `[…]` any one — wider than `fnmatch`, never narrower.
fn may_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    // Past the one character at `at` in the pattern, when it may be `c`.
    let one = |at: usize, c: char| match p[at] {
        '?' => Some(at + 1),
        '[' => {
            let close = p[at + 1..].iter().position(|c| *c == ']');
            Some(at + 1 + close.map_or(0, |i| i + 1))
        }
        '\\' => (p.get(at + 1) == Some(&c)).then_some(at + 2),
        own => (own == c).then_some(at + 1),
    };
    let (mut at, mut read) = (0, 0);
    // The last `*`: what follows it, and how much of the text it leaves. An
    // earlier one never needs to take more. (No recursion: both come from a
    // file; bd DAS-Backup-Manager-eg4j.26.)
    let mut star = None;
    loop {
        if p.get(at) == Some(&'*') {
            at += 1;
            star = Some((at, read));
            continue;
        }
        if at == p.len() && read == t.len() {
            return true;
        }
        let next = (at < p.len() && read < t.len())
            .then(|| one(at, t[read]))
            .flatten();
        if let Some(next) = next {
            at = next;
            read += 1;
        } else if let Some((after, from)) = star.filter(|(_, from)| *from < t.len()) {
            at = after;
            read = from + 1;
            star = Some((after, read));
        } else {
            return false;
        }
    }
}

/// A tmpfiles.d argument as `systemd-tmpfiles` writes it: `\n`, `\t`, `\r`,
/// `\\`, `\xNN` and octal escapes. `None` for another escape, a quote, a `%`
/// specifier or anything that is no UTF-8.
fn unescape(raw: &str) -> Option<String> {
    if raw.contains(['"', '\'', '%']) {
        return None;
    }
    let mut out: Vec<u8> = Vec::new();
    let bytes = raw.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'\\' {
            out.push(bytes[i]);
            i += 1;
            continue;
        }
        let next = *bytes.get(i + 1)?;
        match next {
            b'n' => out.push(b'\n'),
            b't' => out.push(b'\t'),
            b'r' => out.push(b'\r'),
            b'\\' => out.push(b'\\'),
            b'x' => {
                let hex = raw.get(i + 2..i + 4)?;
                out.push(u8::from_str_radix(hex, 16).ok()?);
                i += 2;
            }
            b'0'..=b'7' => {
                let octal = raw.get(i + 1..i + 4)?;
                out.push(u8::from_str_radix(octal, 8).ok()?);
                i += 2;
            }
            _ => return None,
        }
        i += 2;
    }
    String::from_utf8(out).ok()
}

impl Declared {
    /// What is declared at `rel`, root-relative (`run/initramfs`), if
    /// exactly one plain line declares it and nothing else could change it,
    /// but for one `w+` line that appends to a declared file (plymouth's to
    /// mkinitcpio's): systemd makes the file before it writes to it, wherever
    /// the two lines sort. Of two `w+` lines the order is not told.
    fn entry(&self, rel: &str) -> Option<Entry> {
        let path = format!("/{}", rel.trim_matches('/'));
        if path != "/run" && !path.starts_with("/run/") {
            return None;
        }
        if !self.steps.take(self.lines.len()) {
            return None;
        }
        let mut own = None;
        let mut appended = None;
        for line in &self.lines {
            if has_glob(&line.path) {
                // A glob that may match the path, or a parent of it, by either name.
                if parents(&path)
                    .any(|at| may_match(&line.path, at) || may_match(&line.path, &alias(at)))
                {
                    return None;
                }
            } else if line.path == path {
                let slot = if line.kind == 'w' && line.modifiers == "+" {
                    &mut appended
                } else {
                    &mut own
                };
                if slot.replace(line).is_some() {
                    return None;
                }
            } else if path.starts_with(&format!("{}/", line.path)) && line.kind != 'd' {
                // Something but a plain directory is made of a parent.
                return None;
            }
        }
        let own = own?;
        if !own.modifiers.chars().all(|c| matches!(c, '+' | '-' | '!')) {
            return None;
        }
        match (own.kind, appended) {
            ('d', None) => Some(Entry::Dir),
            ('f', appended) => {
                let mut text = unescape(own.argument.as_deref().unwrap_or_default())?;
                if let Some(line) = appended {
                    text.push_str(&unescape(line.argument.as_deref()?)?);
                }
                Some(Entry::File(text))
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_fields_of_a_line_and_its_argument_as_the_rest() {
        assert_eq!(
            split_fields("f+ /run/a 0644 root root - HOOKS=(a b)\\n").unwrap(),
            [
                "f+",
                "/run/a",
                "0644",
                "root",
                "root",
                "-",
                "HOOKS=(a b)\\n"
            ]
        );
        assert_eq!(
            split_fields("d \"/run/with space\" 0755").unwrap(),
            ["d", "/run/with space", "0755"]
        );
        assert!(split_fields("d /run/a\\040b").is_none());
        assert!(split_fields("d \"/run/a").is_none());
    }

    #[test]
    fn a_path_is_under_run_by_itself_through_a_link_or_as_a_glob_that_may_reach_it() {
        assert_eq!(under_run("/run/x").as_deref(), Some("/run/x"));
        assert_eq!(under_run("/var/run/x").as_deref(), Some("/run/x"));
        assert_eq!(under_run("/var/lock").as_deref(), Some("/run/lock"));
        assert_eq!(under_run("/r*/x").as_deref(), Some("/r*/x"));
        assert_eq!(under_run("/*").as_deref(), Some("/*"));
        assert_eq!(under_run("/runner"), None);
        assert_eq!(under_run("/var/lib/x"), None);
        // /var/* may be /var/run.
        assert_eq!(under_run("/var/*").as_deref(), Some("/var/*"));
        assert_eq!(under_run("/var/lib/*"), None);
    }

    #[test]
    fn a_glob_matches_wider_never_narrower() {
        assert!(may_match("/run/init*", "/run/initramfs"));
        assert!(may_match("/run/*", "/run/a/b"));
        assert!(may_match("/run/mk[i]n", "/run/mkin"));
        assert!(may_match("/run/?", "/run/a"));
        assert!(!may_match("/run/init*", "/run/other"));
        assert!(!may_match("/run/?", "/run/ab"));
    }

    #[test]
    fn an_argument_is_unescaped_as_tmpfiles_does_or_not_at_all() {
        assert_eq!(
            unescape("a\\nb\\\\c\\x41\\101").as_deref(),
            Some("a\nb\\cAA")
        );
        assert_eq!(unescape(""), Some(String::new()));
        assert!(unescape("\\q").is_none());
        assert!(unescape("\\x4").is_none());
        assert!(unescape("%t").is_none());
        assert!(unescape("'x'").is_none());
    }

    #[test]
    fn only_the_modifiers_plus_minus_and_bang_leave_a_line_declared() {
        let declared = |kind: &str| {
            let (lines, _) = parse(&format!("{kind} /run/x 0644 root root - A\n")).unwrap();
            Declared {
                lines,
                steps: Steps::new(super::super::MAX_STEPS),
            }
            .entry("run/x")
        };
        assert_eq!(declared("f+!"), Some(Entry::File("A".into())));
        assert_eq!(declared("d-"), Some(Entry::Dir));
        for kind in ["f?", "f=", "f~", "f^", "f$", "d*x"] {
            assert_eq!(declared(kind), None, "{kind}");
        }
    }

    #[test]
    fn a_bracket_or_an_escaped_character_in_a_glob_matches_one_and_the_rest_must_too() {
        assert!(!may_match("/run/[ab]c", "/run/ax"));
        assert!(!may_match("/run/[ab]", "/run/"));
        assert!(may_match("/run/\\*b", "/run/*b"));
        assert!(!may_match("/run/\\*b", "/run/*c"));
        assert!(!may_match("/run/\\*b", "/run/xb"));
    }

    #[test]
    fn each_escape_of_an_argument_is_read_whole_and_what_follows_it_kept() {
        assert_eq!(unescape("a\\tb\\rc").as_deref(), Some("a\tb\rc"));
        assert_eq!(unescape("\\101b\\x42c").as_deref(), Some("AbBc"));
    }

    #[test]
    fn a_blank_line_and_a_comment_say_nothing_whatever_is_in_them() {
        // Read as lines, the comments would be errors: a `..` in a path.
        let (lines, outside) = parse("\n  \n# /run/../x\n; /run/../x\n").unwrap();
        assert!(lines.is_empty() && outside.is_empty());
        assert!(parse("d /run/../x\n").is_err());
    }

    #[test]
    fn run_itself_can_be_declared_and_nothing_beside_it() {
        let (lines, _) = parse("d /run 0755\n").unwrap();
        let declared = Declared {
            lines,
            steps: Steps::new(super::super::MAX_STEPS),
        };
        assert_eq!(declared.entry("run"), Some(Entry::Dir));
        assert_eq!(declared.entry("runner"), None);
    }

    #[test]
    fn a_glob_that_stands_for_more_names_than_the_most_looked_at_may_be_a_link() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir(root.join("d")).unwrap();
        for n in 0..MAX_NAMES {
            std::fs::write(root.join(format!("d/{n}")), "").unwrap();
        }
        assert!(!parent_is_link(
            root,
            "/d/*",
            &Steps::new(super::super::MAX_STEPS)
        ));
        std::fs::write(root.join("d/more"), "").unwrap();
        assert!(parent_is_link(
            root,
            "/d/*",
            &Steps::new(super::super::MAX_STEPS)
        ));
    }

    /// The most names a copied tree may hold is counted over the whole tree,
    /// and exactly that many are still read.
    #[test]
    fn a_copied_tree_is_read_up_to_the_most_names_counted_over_all_its_directories() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let mounts = Mounts {
            points: Vec::new(),
            fstab: None,
            declared: None,
            siblings: Vec::new(),
        };
        let plain = |source: &str| {
            let line = Outside {
                kind: 'C',
                path: "/etc/d".to_string(),
                argument: Some(source.to_string()),
            };
            copies_no_link(root, &line, &mounts, &Steps::new(super::super::MAX_STEPS))
        };
        let fill = |rel: &str, names: usize| {
            std::fs::create_dir_all(root.join(rel)).unwrap();
            for n in 0..names {
                std::fs::write(root.join(format!("{rel}/{n}")), "").unwrap();
            }
        };
        fill("flat", MAX_NAMES);
        assert!(plain("/flat"));
        fill("flat", MAX_NAMES + 1);
        assert!(!plain("/flat"));
        // One name for `sub`, then more than what is left.
        fill("deep/sub", MAX_NAMES);
        assert!(!plain("/deep"));
    }

    /// No path that long is anything (bd DAS-Backup-Manager-eg4j.36).
    #[test]
    fn a_path_longer_than_the_kernel_takes_declares_nothing() {
        let path = |dir: &str, len: usize| format!("{dir}{}", "a".repeat(len - dir.len()));
        for dir in ["/run/", "/etc/"] {
            assert!(parse(&format!("d {} 0755\n", path(dir, 4095))).is_ok());
            assert!(parse(&format!("d {} 0755\n", path(dir, 4096))).is_err());
        }
    }

    #[test]
    fn a_long_path_or_many_stars_are_matched_without_nesting() {
        let long = format!("/{}", "a".repeat(60_000));
        assert!(may_match(&long, &long));
        let stars = format!("/{}b", "*a".repeat(40));
        assert!(!may_match(&stars, &format!("/{}", "a".repeat(80))));
        assert!(may_match("/*a*b?", "/xaxbxbc"));
        assert!(!may_match("/*a*b?", "/xaxbxb"));
    }

    #[test]
    fn comparing_long_paths_costs_more_steps_than_short_ones() {
        assert_eq!(compare_cost("/run/a", "/run/b"), 1);
        assert_eq!(compare_cost(&"a".repeat(4096), "abc"), 4);
    }

    #[test]
    fn a_link_at_a_glob_is_on_the_way_of_every_path_it_matches() {
        let (lines, _) = parse("L /run/a* - - - - /etc\nd /run/ab/c\n").unwrap();
        assert!(through_a_link(&lines, &Steps::new(super::super::MAX_STEPS)));
    }

    #[test]
    fn a_link_a_parents_glob_does_not_match_is_not_on_its_way() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("d/a1")).unwrap();
        std::os::unix::fs::symlink("a1", root.join("d/other")).unwrap();
        assert!(!parent_is_link(
            root,
            "/d/a*",
            &Steps::new(super::super::MAX_STEPS)
        ));
    }
}
