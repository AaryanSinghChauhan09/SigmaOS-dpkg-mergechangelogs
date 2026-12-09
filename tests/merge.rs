//! AAA integration tests for sigmaos-dpkg-mergechangelogs.
//! Each test spawns the built binary against fixture changelogs in a
//! private temp dir and asserts on stdout/stderr/exit status.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const BIN: &str = env!("CARGO_BIN_EXE_sigmaos-dpkg-mergechangelogs");

fn fixture_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("mcl-test-{}-{}", std::process::id(), tag));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn write(dir: &Path, name: &str, content: &str) -> PathBuf {
    let p = dir.join(name);
    let mut f = std::fs::File::create(&p).unwrap();
    f.write_all(content.as_bytes()).unwrap();
    p
}

fn run(dir: &Path, args: &[&str]) -> Output {
    Command::new(BIN)
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap()
}

const BASE: &str = "foo (1.0-1) unstable; urgency=low\n\n  * initial change.\n\n -- A U Thor <a@b>  Mon, 01 Jan 2024 10:00:00 +0000\n";
const NEW_A: &str = "foo (1.1-1) unstable; urgency=low\n\n  * change from A.\n\n -- A U Thor <a@b>  Tue, 02 Jan 2024 10:00:00 +0000\n\nfoo (1.0-1) unstable; urgency=low\n\n  * initial change.\n\n -- A U Thor <a@b>  Mon, 01 Jan 2024 10:00:00 +0000\n";
const NEW_B: &str = "foo (1.1-1) unstable; urgency=low\n\n  * change from B.\n\n -- B U Thor <b@c>  Wed, 03 Jan 2024 10:00:00 +0000\n\nfoo (1.0-1) unstable; urgency=low\n\n  * initial change.\n\n -- A U Thor <a@b>  Mon, 01 Jan 2024 10:00:00 +0000\n";

#[test]
fn merges_three_way_identically() {
    // Arrange
    let dir = fixture_dir("basic");
    write(&dir, "old.ch", BASE);
    write(&dir, "a.ch", NEW_A);
    write(&dir, "b.ch", NEW_B);
    // Act
    let out = run(&dir, &["old.ch", "a.ch", "b.ch"]);
    // Assert — fallback merge (no Algorithm::Merge) emits conflict block
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("<<<<<<<"),
        "expected conflict markers:\n{stdout}"
    );
    assert!(stdout.contains("change from A."));
    assert!(stdout.contains("change from B."));
    assert!(stdout.contains("initial change."));
    // divergent trailers on the new 1.1 entries conflict -> exit 1
    assert_eq!(out.status.code(), Some(1));
}

#[test]
fn identical_inputs_emit_single_copy() {
    // Arrange
    let dir = fixture_dir("ident");
    write(&dir, "old.ch", BASE);
    // Act
    let out = run(&dir, &["old.ch", "old.ch", "old.ch"]);
    // Assert
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(stdout.matches("initial change.").count(), 1);
    assert_eq!(out.status.code(), Some(0));
}

#[test]
fn trailer_conflict_sets_exit_one() {
    // Arrange — same version+changes, three different trailers so both
    // sides changed relative to old
    let dir = fixture_dir("tconf");
    let o = "foo (1.0-1) unstable; urgency=low\n\n  * x.\n\n -- O <o@o>  Sun, 31 Dec 2023 10:00:00 +0000\n";
    let a = "foo (1.0-1) unstable; urgency=low\n\n  * x.\n\n -- A <a@b>  Mon, 01 Jan 2024 10:00:00 +0000\n";
    let b = "foo (1.0-1) unstable; urgency=low\n\n  * x.\n\n -- B <b@c>  Tue, 02 Jan 2024 10:00:00 +0000\n";
    write(&dir, "old.ch", o);
    write(&dir, "a.ch", a);
    write(&dir, "b.ch", b);
    // Act
    let out = run(&dir, &["old.ch", "a.ch", "b.ch"]);
    // Assert
    assert_eq!(out.status.code(), Some(1));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("<<<<<<<"));
}

#[test]
fn change_conflict_does_not_set_exit_one() {
    // Arrange — changes differ on both sides; fallback emits markers but
    // upstream's missing Algorithm::Merge means no CONFLICT callback fires.
    let dir = fixture_dir("cconf");
    let o = "foo (1.0-1) unstable; urgency=low\n\n  * OOO.\n\n -- A <a@b>  Mon, 01 Jan 2024 10:00:00 +0000\n";
    let a = "foo (1.0-1) unstable; urgency=low\n\n  * AAA.\n\n -- A <a@b>  Mon, 01 Jan 2024 10:00:00 +0000\n";
    let b = "foo (1.0-1) unstable; urgency=low\n\n  * BBB.\n\n -- A <a@b>  Mon, 01 Jan 2024 10:00:00 +0000\n";
    write(&dir, "old.ch", o);
    write(&dir, "a.ch", a);
    write(&dir, "b.ch", b);
    // Act
    let out = run(&dir, &["old.ch", "a.ch", "b.ch"]);
    // Assert
    assert_eq!(out.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("<<<<<<<"));
}

#[test]
fn bad_header_warns_and_continues() {
    // Arrange — a non-indented line matching no known pattern
    let dir = fixture_dir("badhead");
    let bad = "!!! bogus\nfoo (1.0-1) unstable; urgency=low\n\n  * x.\n\n -- A <a@b>  Mon, 01 Jan 2024 10:00:00 +0000\n";
    write(&dir, "old.ch", bad);
    // Act
    let out = run(&dir, &["old.ch", "old.ch", "old.ch"]);
    // Assert
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("badly formatted heading line"), "{stderr}");
    assert!(stderr.contains("(l1)"));
    assert!(stderr.contains("LINE: !!! bogus"), "{stderr}");
}

#[test]
fn invalid_trailer_date_warns() {
    // Arrange — day 32 is out of range for Time::Piece strptime
    let dir = fixture_dir("baddate");
    let bad = "foo (1.0-1) unstable; urgency=low\n\n  * x.\n\n -- A <a@b>  Mon, 32 Jan 2024 10:00:00 +0000\n";
    write(&dir, "old.ch", bad);
    // Act
    let out = run(&dir, &["old.ch", "old.ch", "old.ch"]);
    // Assert
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("cannot parse non-conformant date"),
        "{stderr}"
    );
}

#[test]
fn ancient_tail_is_verbatim() {
    // Arrange — 'Old Changelog:' switches to unparsed-tail mode
    let dir = fixture_dir("ancient");
    let anc = "foo (1.0-1) unstable; urgency=low\n\n  * x.\n\n -- A <a@b>  Mon, 01 Jan 2024 10:00:00 +0000\nOld Changelog:\nancient stuff\nmore ancient\n";
    write(&dir, "old.ch", anc);
    // Act
    let out = run(&dir, &["old.ch", "old.ch", "old.ch"]);
    // Assert
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("Old Changelog:\nancient stuff\nmore ancient"));
    assert_eq!(out.status.code(), Some(0));
}

#[test]
fn usage_errors_exit_two() {
    // Arrange
    let dir = fixture_dir("usage");
    // Act — no args
    let out = run(&dir, &[]);
    // Assert
    assert_eq!(out.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("needs at least three arguments"),
        "{stderr}"
    );
    assert!(stderr.contains("Use --help for program usage information."));
}

#[test]
fn missing_file_is_usage_error() {
    // Arrange
    let dir = fixture_dir("missing");
    write(&dir, "old.ch", BASE);
    // Act
    let out = run(&dir, &["old.ch", "a.ch", "b.ch"]);
    // Assert
    assert_eq!(out.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("file arguments need to exist"), "{stderr}");
}

#[test]
fn merge_unreleased_flag_orders_entries() {
    // Arrange — UNRELEASED sorts before released under --merge-unreleased
    let dir = fixture_dir("unrel");
    let unrel = "foo (1.1-1) UNRELEASED; urgency=low\n\n  * unreleased.\n\n -- A <a@b>  Mon, 01 Jan 2024 10:00:00 +0000\n\nfoo (1.0-1) unstable; urgency=low\n\n  * released.\n\n -- A <a@b>  Sun, 31 Dec 2023 10:00:00 +0000\n";
    write(&dir, "old.ch", BASE);
    write(&dir, "a.ch", unrel);
    write(&dir, "b.ch", unrel);
    // Act
    let out = run(&dir, &["--merge-unreleased", "old.ch", "a.ch", "b.ch"]);
    // Assert — unreleased entry (1.1) emitted before 1.0
    let stdout = String::from_utf8_lossy(&out.stdout);
    let i_unrel = stdout.find("unreleased.").unwrap();
    let i_rel = stdout.find("released.").unwrap();
    assert!(i_unrel < i_rel, "{stdout}");
}

#[test]
fn gzip_input_is_decompressed() {
    // Arrange
    let dir = fixture_dir("gz");
    write(&dir, "old.ch", BASE);
    write(&dir, "a.ch", NEW_A);
    write(&dir, "b.ch", NEW_B);
    let gz = Command::new("gzip")
        .args(["-c", "a.ch"])
        .current_dir(&dir)
        .output()
        .unwrap();
    assert!(gz.status.success());
    std::fs::write(dir.join("a.ch.gz"), &gz.stdout).unwrap();
    // Act
    let out = run(&dir, &["old.ch", "a.ch.gz", "b.ch"]);
    // Assert
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("change from A."), "{stdout}");
}

#[test]
fn out_file_receives_merged_changelog() {
    // Arrange
    let dir = fixture_dir("outfile");
    write(&dir, "old.ch", BASE);
    write(&dir, "a.ch", NEW_A);
    write(&dir, "b.ch", NEW_B);
    // Act
    let out = run(&dir, &["old.ch", "a.ch", "b.ch", "merged.ch"]);
    // Assert — stdout empty, file written
    assert!(out.stdout.is_empty());
    let content = std::fs::read_to_string(dir.join("merged.ch")).unwrap();
    assert!(content.contains("initial change."));
    // divergent trailers on the new 1.1 entries conflict -> exit 1
    assert_eq!(out.status.code(), Some(1));
}

#[test]
fn out_dash_writes_to_stdout() {
    // Arrange
    let dir = fixture_dir("outdash");
    write(&dir, "old.ch", BASE);
    write(&dir, "a.ch", NEW_A);
    write(&dir, "b.ch", NEW_B);
    // Act
    let out = run(&dir, &["old.ch", "a.ch", "b.ch", "-"]);
    // Assert
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("initial change."), "{stdout}");
}

#[test]
fn entry_deleted_on_both_sides_is_dropped() {
    // Arrange — old has 1.0, both new files drop it
    let dir = fixture_dir("drop");
    let new_only = "foo (1.1-1) unstable; urgency=low\n\n  * only new.\n\n -- A <a@b>  Tue, 02 Jan 2024 10:00:00 +0000\n";
    write(&dir, "old.ch", NEW_A);
    write(&dir, "a.ch", new_only);
    write(&dir, "b.ch", new_only);
    // Act
    let out = run(&dir, &["old.ch", "a.ch", "b.ch"]);
    // Assert — the shared 1.0 entry is gone entirely
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(!stdout.contains("initial change."), "{stdout}");
    assert!(stdout.contains("only new."));
}

#[test]
fn version_comparison_orders_entries() {
    // Arrange — old ascending 1.0,1.1; new prepends 2.0 on both sides
    let dir = fixture_dir("order");
    let v2 = "foo (2.0-1) unstable; urgency=low\n\n  * v2.\n\n -- A <a@b>  Thu, 04 Jan 2024 10:00:00 +0000\n\n";
    write(&dir, "old.ch", NEW_A);
    write(&dir, "a.ch", &format!("{v2}{NEW_A}"));
    write(&dir, "b.ch", &format!("{v2}{NEW_A}"));
    // Act
    let out = run(&dir, &["old.ch", "a.ch", "b.ch"]);
    // Assert — 2.0 entry before 1.1 before 1.0
    let stdout = String::from_utf8_lossy(&out.stdout);
    let i2 = stdout.find("v2.").unwrap();
    let i11 = stdout.find("change from A.").unwrap();
    let i10 = stdout.find("initial change.").unwrap();
    assert!(i2 < i11 && i11 < i10, "{stdout}");
}

#[test]
fn help_prints_usage() {
    // Arrange
    let dir = fixture_dir("help");
    // Act
    let out = run(&dir, &["--help"]);
    // Assert
    assert_eq!(out.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("dpkg-mergechangelogs"), "{stdout}");
}

#[test]
fn version_prints_version() {
    // Arrange
    let dir = fixture_dir("ver");
    // Act
    let out = run(&dir, &["--version"]);
    // Assert
    assert_eq!(out.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("mergechangelogs"), "{stdout}");
}
