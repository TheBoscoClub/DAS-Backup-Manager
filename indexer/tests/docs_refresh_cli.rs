//! `btrdasd docs refresh` as a user runs it: what it prints, writes and exits
//! with, over a temporary directory and configuration.

use std::path::Path;
use std::process::Command;

const STALE: &str = "<!-- btrdasd:subvolumes source=s -->\nold\n<!-- /btrdasd:subvolumes -->\n";
const FRESH: &str = "<!-- btrdasd:subvolumes source=s -->\n@\n<!-- /btrdasd:subvolumes -->\n";

/// `docs refresh` with every path under `dir`: list blocks only, so nothing on
/// the host is read, and an empty template directory, never the installed one.
fn refresh(dir: &Path, check: bool) -> (Option<i32>, String) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_btrdasd"));
    cmd.args(["docs", "refresh", "--config"])
        .arg(dir.join("config.toml"))
        .arg("--dir")
        .arg(dir.join("docs"))
        .arg("--templates")
        .arg(dir.join("templates"));
    if check {
        cmd.arg("--check");
    }
    let out = cmd.output().expect("spawn btrdasd");
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
    )
}

#[test]
fn a_check_reports_and_writes_nothing_and_a_refresh_writes() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path();
    std::fs::write(
        p.join("config.toml"),
        r#"[general]
version = "0.7.22"
install_prefix = "/usr"
db_path = "/nonexistent/index.db"
[init]
system = "systemd"
[schedule]
incremental = "03:00"
full = "Sun 04:00"
randomized_delay_min = 30
[[source]]
label = "s"
volume = "/vol"
device = "UUID=5eed0001-0000-4000-8000-000000000001"
[[source.subvolumes]]
name = "@"
[[target]]
label = "t"
serial = "SERIAL01"
mount = "/mnt/t"
role = "primary"
[target.retention]
daily = 7
[email]
enabled = false
[gui]
enabled = false
"#,
    )
    .unwrap();
    std::fs::create_dir(p.join("docs")).unwrap();
    std::fs::create_dir(p.join("templates")).unwrap();
    let doc = p.join("docs/list.md");
    std::fs::write(&doc, STALE).unwrap();
    let line = |word: &str| format!("{word} {}\n", doc.display());

    assert_eq!(refresh(p, true), (Some(1), line("would update")));
    assert_eq!(std::fs::read_to_string(&doc).unwrap(), STALE);

    assert_eq!(refresh(p, false), (Some(0), line("updated     ")));
    assert_eq!(std::fs::read_to_string(&doc).unwrap(), FRESH);

    assert_eq!(refresh(p, true), (Some(0), line("current     ")));

    // A device inventory while its target is not mounted: nothing is read, the
    // command says so and a never-read block says so.
    let config = std::fs::read_to_string(p.join("config.toml")).unwrap();
    let mount = format!(
        "mount_uuid = \"5eed0002-0000-4000-8000-000000000002\"\nmount = \"{}\"",
        p.join("mnt").display()
    );
    std::fs::write(
        p.join("config.toml"),
        config.replace("mount = \"/mnt/t\"", &mount),
    )
    .unwrap();
    std::fs::write(
        &doc,
        "<!-- btrdasd:devices -->\n<!-- /btrdasd:devices -->\n",
    )
    .unwrap();
    let note = "not read     target \"t\" is not mounted: devices blocks are left as they were\n";
    assert_eq!(refresh(p, false), (Some(0), line("updated     ") + note));
    assert!(
        std::fs::read_to_string(&doc)
            .unwrap()
            .contains("[FILL IN: device inventory, not read yet]")
    );
}
