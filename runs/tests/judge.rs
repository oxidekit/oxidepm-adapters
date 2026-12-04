use std::fs::{self, File};
use std::io::{Seek, SeekFrom, Write};
use std::time::{Duration, Instant};

use oxidepm_adapter_runs::caps::{CapKind, Ended};
use oxidepm_adapter_runs::line_judge::{judge_row, PassRule, Row, RowInput, RowVerdict};
use oxidepm_adapter_runs::summary::{write_summary, Summary, SummaryRow, SummaryVerdict};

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

fn summary_sample(verdict: RowVerdict) -> Summary {
    use oxidepm_adapter_runs::caps::Caps;
    use oxidepm_adapter_runs::record::Identity;

    let run = Identity {
        run_id: "run-1".into(),
        verb: "runs-exec".into(),
        campaign: "builds".into(),
        scope_hash: "0".repeat(64),
        source_id: Some("rev-1".into()),
        tree_hash: Some("tree-1".into()),
        caps: Caps::new(None, None).unwrap(),
    };
    Summary::new(
        &run,
        vec![SummaryRow::new(
            "build".into(),
            &verdict,
            "runs/logs/run-1.log".into(),
            "0".repeat(64),
            123,
        )],
        vec![],
        vec![],
        124,
    )
}

#[test]
fn the_summary_requires_nonempty_passing_rows_and_full_coverage() {
    use oxidepm_adapter_runs::line_judge::FailureCode;

    let passing = summary_sample(RowVerdict::Pass);
    let failing = summary_sample(RowVerdict::Fail {
        code: FailureCode::PassLineMissing,
        text: "missing".into(),
    });
    let declared = ["server".into(), "client".into()];
    let covered = ["client".into()];
    assert_eq!(
        Summary::verdict_from_rows(&passing.rows, &declared, &covered),
        SummaryVerdict::PartialPass
    );
    assert_eq!(
        Summary::verdict_from_rows(&passing.rows, &declared, &declared),
        SummaryVerdict::Pass
    );
    assert_eq!(
        Summary::verdict_from_rows(&passing.rows, &[], &[]),
        SummaryVerdict::Pass
    );
    assert_eq!(
        Summary::verdict_from_rows(&[], &[], &[]),
        SummaryVerdict::Fail
    );
    assert_eq!(
        Summary::verdict_from_rows(&passing.rows, &declared, &["unexpected".into()]),
        SummaryVerdict::Fail
    );
    let rows = [passing.rows[0].clone(), failing.rows[0].clone()];
    assert_eq!(
        Summary::verdict_from_rows(&rows, &declared, &covered),
        SummaryVerdict::Fail
    );
}

#[test]
fn a_summary_is_private_write_once_and_hashes_its_written_bytes() {
    use oxidepm_adapter_runs::record::Store;
    use sha2::{Digest, Sha256};
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    let summary = summary_sample(RowVerdict::Pass);
    let (path, sha) = write_summary(store.dir(), &summary).unwrap();
    assert_eq!(path, dir.path().join("runs/summaries/run-1.json"));
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let bytes = fs::read(&path).unwrap();
    assert_eq!(sha, format!("{:x}", Sha256::digest(&bytes)));
    assert_eq!(serde_json::from_slice::<Summary>(&bytes).unwrap(), summary);
    assert_eq!(
        write_summary(store.dir(), &summary).unwrap_err().kind(),
        std::io::ErrorKind::AlreadyExists
    );
    assert_eq!(fs::read(&path).unwrap(), bytes);
}

#[test]
fn written_summary_text_cannot_carry_terminal_controls() {
    use oxidepm_adapter_runs::line_judge::FailureCode;
    use oxidepm_adapter_runs::record::Store;

    let mut summary = summary_sample(RowVerdict::Fail {
        code: FailureCode::ForbiddenLine,
        text: "forbidden".into(),
    });
    summary.rows[0].text = format!("\u{1b}[31mbad\u{1b}[0m\0\t\n{}", "é".repeat(240));
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    let (path, _) = write_summary(store.dir(), &summary).unwrap();
    let saved: Summary = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    let text = &saved.rows[0].text;
    assert_eq!(text.chars().count(), 200);
    assert!(text.chars().all(|c| !c.is_control()));
    assert!(text.contains("bad"));
}

#[test]
fn sample_summaries_match_the_schema_keys_and_enums() {
    use oxidepm_adapter_runs::line_judge::FailureCode;
    use oxidepm_adapter_runs::summary::ProofLevel;
    use serde_json::{json, Value};

    fn check_keys(document: &Value, schema: &Value) {
        for key in schema["required"].as_array().unwrap() {
            assert!(document.get(key.as_str().unwrap()).is_some(), "{key}");
        }
        for key in document.as_object().unwrap().keys() {
            assert!(schema["properties"].get(key).is_some(), "{key}");
        }
    }

    let schema: Value =
        serde_json::from_str(include_str!("../schemas/runs-summary.schema.json")).unwrap();
    let row_schema = &schema["$defs"]["row"];
    let sample = summary_sample(RowVerdict::Pass);
    let mut proof = summary_sample(RowVerdict::Fail {
        code: FailureCode::ProofCountMismatch,
        text: "expect frames (pattern 2) failed".into(),
    });
    proof.proof_level = Some(ProofLevel::BotProven);
    let mut acknowledged = proof.clone();
    acknowledged.proof_level = Some(ProofLevel::PlayerSeen);
    let mut partial = sample.clone();
    partial.areas_declared.push("build".into());
    partial.verdict = Summary::verdict_from_rows(&partial.rows, &partial.areas_declared, &[]);
    let failing = summary_sample(RowVerdict::Fail {
        code: FailureCode::NonzeroExit,
        text: "the program exited with code 1".into(),
    });

    let mut capped = summary_sample(RowVerdict::Fail {
        code: FailureCode::Capped,
        text: "money cap reached".into(),
    });
    capped.verdict = SummaryVerdict::Capped;
    let mut stopped = summary_sample(RowVerdict::Fail {
        code: FailureCode::Aborted,
        text: "campaign stopped".into(),
    });
    stopped.verdict = SummaryVerdict::Stopped;
    let protected = summary_sample(RowVerdict::Fail {
        code: FailureCode::ProtectedPathChanged,
        text: "protected files changed".into(),
    });

    assert_eq!(
        schema["properties"]["verdict"]["enum"],
        json!(["PASS", "FAIL", "PARTIAL PASS", "CAPPED", "STOPPED"])
    );
    assert_eq!(
        schema["properties"]["proof_level"]["enum"],
        json!(["bot-proven", "player-seen"])
    );
    assert!(serde_json::to_value(&sample)
        .unwrap()
        .get("proof_level")
        .is_none());
    for summary in [
        sample,
        partial,
        failing,
        capped,
        stopped,
        protected,
        proof,
        acknowledged,
    ] {
        let value = serde_json::to_value(&summary).unwrap();
        check_keys(&value, &schema);
        assert_eq!(value["schema"], schema["properties"]["schema"]["const"]);
        assert_eq!(value["version"], schema["properties"]["version"]["const"]);
        assert!(schema["properties"]["verdict"]["enum"]
            .as_array()
            .unwrap()
            .contains(&value["verdict"]));
        if let Some(level) = value.get("proof_level") {
            assert!(schema["properties"]["proof_level"]["enum"]
                .as_array()
                .unwrap()
                .contains(level));
        }
        for row in value["rows"].as_array().unwrap() {
            check_keys(row, row_schema);
            for field in ["verdict", "code"] {
                assert!(row_schema["properties"][field]["enum"]
                    .as_array()
                    .unwrap()
                    .contains(&row[field]));
            }
        }
    }
}
