mod support;

use std::io::Write;
use std::process::Stdio;
use std::time::{Duration, Instant};

use support::{git_command, Fixture};

#[test]
fn a_5000_commit_history_is_scanned_within_the_caps() {
    let fixture = Fixture::new();
    let mut git = git_command(fixture.root.path())
        .args(["fast-import", "--quiet"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = std::io::BufWriter::new(git.stdin.take().unwrap());
    for index in 1..=5_000 {
        let body = format!("ordinary content {index}\n");
        writeln!(input, "commit refs/heads/main\ncommitter Fixture <fixture@example.invalid> {index} +0000\ndata 0\nM 100644 inline fixture.txt\ndata {}", body.len()).unwrap();
        writeln!(input, "{body}").unwrap();
    }
    writeln!(input, "done").unwrap();
    input.flush().unwrap();
    drop(input);
    assert!(git.wait().unwrap().success());

    let mut scanner = fixture.scanner("[leak]\nmax_commits_per_pass = 5000");
    let started = Instant::now();
    let report = scanner.scan(1_000).unwrap();
    let elapsed = started.elapsed();
    eprintln!("Scanned the packed 5000-commit fixture in {elapsed:?}");
    let report = &serde_json::to_value(report).unwrap()["diff"]["project"];
    assert_eq!(report["commits_scanned"], 5_000);
    assert_eq!(report["commits_left"], 0);
    assert!(report["not_checked"].is_null());
    assert!(elapsed < Duration::from_secs(120));
}
