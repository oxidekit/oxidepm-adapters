use std::fs::{self, File};
use std::io::{Seek, SeekFrom, Write};
use std::time::{Duration, Instant};

use oxidepm_adapter_runs::caps::{CapKind, Ended};
use oxidepm_adapter_runs::line_judge::{judge_row, PassRule, Row, RowInput, RowVerdict};

fn row(pass: Option<&str>) -> Row {
    Row {
        pass: pass.map(|pattern| PassRule::new(pattern).unwrap()),
        ..Row::new("build")
    }
}

fn input(bytes: &[u8], exit: Ended) -> (tempfile::TempDir, RowInput) {
    let dir = tempfile::tempdir().unwrap();
    let log_path = dir.path().join("run.log");
    fs::write(&log_path, bytes).unwrap();
    (dir, RowInput { exit, log_path })
}

fn failure(verdict: RowVerdict, expected: &str) {
    match verdict {
        RowVerdict::Fail { code, .. } => assert_eq!(code.as_str(), expected),
        RowVerdict::Pass => panic!("expected {expected}, got a pass"),
    }
}

#[test]
fn a_zero_exit_without_a_pass_rule_fails() {
    let (_dir, input) = input(b"BUILD OK\n", Ended::Exited(0));
    failure(judge_row(&row(None), &input), "no_pass_line_declared");
}

#[test]
fn a_declared_pass_line_must_be_present() {
    let (_dir, log) = input(b"starting\r\nBUILD OK\r\nfinished", Ended::Exited(0));
    assert_eq!(judge_row(&row(Some("^BUILD OK$")), &log), RowVerdict::Pass);
    failure(
        judge_row(&row(Some("^TEST OK$")), &log),
        "pass_line_missing",
    );
}

#[test]
fn counts_matching_lines_once_and_requires_at_least_one() {
    let (_dir, log) = input(b"OK OK\nother\n", Ended::Exited(0));
    let mut row = row(Some("OK"));
    row.min_pass_count = 2;
    failure(judge_row(&row, &log), "pass_line_missing");
    fs::write(&log.log_path, b"OK\nOK").unwrap();
    assert_eq!(judge_row(&row, &log), RowVerdict::Pass);
    row.min_pass_count = 0;
    fs::write(&log.log_path, b"nothing here").unwrap();
    failure(judge_row(&row, &log), "pass_line_missing");
}

#[test]
fn a_forbidden_line_wins_even_after_a_pass_line() {
    let (_dir, log) = input(b"BUILD OK\nWARNING: did not finish\n", Ended::Exited(0));
    let mut row = row(Some("^BUILD OK$"));
    row.forbid = vec![
        PassRule::new("^ERROR").unwrap(),
        PassRule::new("^WARNING").unwrap(),
    ];
    failure(judge_row(&row, &log), "forbidden_line");
    row.pass = None;
    failure(judge_row(&row, &log), "forbidden_line");
}

#[test]
fn an_unsuccessful_exit_wins_over_log_lines() {
    for (exit, code) in [
        (Ended::Exited(7), "nonzero_exit"),
        (Ended::Signaled(libc::SIGTERM), "signaled"),
        (Ended::Capped(CapKind::Wall), "capped"),
        (Ended::Capped(CapKind::Money), "capped"),
        (Ended::Aborted, "aborted"),
    ] {
        let (_dir, log) = input(b"BUILD OK\nERROR\n", exit);
        let mut row = row(Some("^BUILD OK$"));
        assert_eq!(judge_row(&row, &log).code().unwrap().as_str(), code);
        row.forbid.push(PassRule::new("^ERROR$").unwrap());
        failure(judge_row(&row, &log), code);
    }
}

#[test]
fn nested_repetitions_scan_a_megabyte_quickly() {
    let mut text = vec![b'a'; 64 * 1024 - 1];
    text.extend_from_slice(b"!\n");
    let (_dir, log) = input(&text, Ended::Exited(0));
    let row = row(Some("(a+)+$"));
    let started = Instant::now();
    failure(judge_row(&row, &log), "pass_line_missing");
    fs::write(&log.log_path, vec![b'a'; 1024 * 1024]).unwrap();
    assert_eq!(judge_row(&row, &log), RowVerdict::Pass);
    assert!(started.elapsed() < Duration::from_secs(2));
}

#[test]
fn invalid_and_oversized_patterns_are_refused() {
    for pattern in ["[", &"x".repeat(257), r"(?:\p{L}{100}){100}"] {
        assert!(PassRule::new(pattern).is_err(), "{pattern}");
    }
    let source = "é".repeat(256);
    assert_eq!(PassRule::new(&source).unwrap().source(), source);
}

#[test]
fn long_lines_are_cut_and_invalid_utf8_is_lossy() {
    let (_dir, log) = input(b"", Ended::Exited(0));
    let mut file = File::create(&log.log_path).unwrap();
    file.write_all(b"BUILD OK \xff").unwrap();
    file.seek(SeekFrom::Start(10 * 1024 * 1024)).unwrap();
    file.write_all(b"HIDDEN\nVISIBLE \xff\n").unwrap();
    drop(file);
    let mut row = row(Some("^BUILD OK �"));
    row.min_pass_count = 1;
    row.forbid.push(PassRule::new("HIDDEN").unwrap());
    assert_eq!(judge_row(&row, &log), RowVerdict::Pass);
    row.forbid.push(PassRule::new("^VISIBLE �$").unwrap());
    failure(judge_row(&row, &log), "forbidden_line");
}

#[test]
fn the_scan_stops_at_sixty_four_mebibytes() {
    let (_dir, log) = input(b"", Ended::Exited(0));
    let mut file = File::create(&log.log_path).unwrap();
    file.seek(SeekFrom::Start(64 * 1024 * 1024)).unwrap();
    file.write_all(b"\nBUILD OK\n").unwrap();
    drop(file);
    failure(
        judge_row(&row(Some("^BUILD OK$")), &log),
        "pass_line_missing",
    );
}

#[test]
fn an_unreadable_log_cannot_pass() {
    let (_dir, log) = input(b"BUILD OK\n", Ended::Exited(0));
    fs::remove_file(&log.log_path).unwrap();
    failure(
        judge_row(&row(Some("^BUILD OK$")), &log),
        "pass_line_missing",
    );
}
