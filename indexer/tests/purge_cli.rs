//! What `btrdasd purge` prints before it does anything. Every run here names a
//! config and an index that do not exist, so it stops at the config: before
//! any lock, mount or deletion.

use std::process::Command;

/// Stdout of `btrdasd [--json] purge` stopped at its missing config.
fn purge_without_a_config(json: bool) -> String {
    let dir = tempfile::tempdir().unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_btrdasd"));
    if json {
        cmd.arg("--json");
    }
    let out = cmd
        .args(["purge", "*no-such-file", "--dry-run", "--config"])
        .arg(dir.path().join("absent.toml"))
        .arg("--db")
        .arg(dir.path().join("absent.db"))
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn purge_says_what_it_deletes_first_and_json_output_stays_json() {
    let said = purge_without_a_config(false);
    assert!(said.contains("Whole snapshots are deleted"), "{said}");
    assert_eq!(purge_without_a_config(true), "");
}
