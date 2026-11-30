mod common;
#[path = "common/service.rs"]
mod service;

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;

use common::row;
use oxidepm_adapter_ledger::{RowState, Store};
use serde_json::json;
use service::{invoke, result, setup};

const DECISIONS: &str = include_str!("fixtures/decisions.md");
const BRIEF: &str = include_str!("fixtures/brief.md");

#[test]
fn lint_names_the_decision_and_matches_whole_terms() {
    let Some(env) = setup() else { return };
    result(invoke(
        &env,
        &[],
        &["decision", "import", "release", DECISIONS],
    ));
    let lint = env.cli_raw(&["ledger", "lint", "release", "--decisions", "--", BRIEF]);
    assert_eq!(lint.code, 1, "{}", lint.all());
    assert!(lint.stdout.contains("Decision 34"), "{}", lint.all());
    assert!(
        lint.stdout
            .contains("Remove `legacy-runner` and `PKG-12` from the release."),
        "{}",
        lint.all()
    );
    let lint = result(invoke(
        &env,
        &[],
        &[
            "lint",
            "release",
            "--decisions",
            "Use legacy-runner-next and PKG-123.",
        ],
    ));
    assert_eq!(lint["findings"], json!([]));
    assert_eq!(
        result(invoke(
            &env,
            &[],
            &["lint", "another", "--decisions", BRIEF]
        ))["findings"],
        json!([])
    );
    assert!(!env
        .adapter_state_dir("ledger")
        .join("ledgers/another")
        .exists());
}

#[test]
fn superseded_decisions_show_their_successor_and_keep_the_original_text() {
    let Some(env) = setup() else { return };
    let first = result(invoke(
        &env,
        &[],
        &[
            "decision",
            "add",
            "release",
            "2026-11-26",
            "Keep the old builder",
            "--link",
            "https://example.org/builders",
            "--removed",
            "old-builder",
        ],
    ));
    assert_eq!(first["decision"]["n"], 1);
    assert_eq!(first["decision"]["status"], "removed");
    let second = result(invoke(
        &env,
        &[],
        &[
            "decision",
            "add",
            "release",
            "2026-11-27",
            "Keep the new builder",
        ],
    ));
    assert_eq!(second["decision"]["n"], 2);
    let path = env
        .adapter_state_dir("ledger")
        .join("ledgers/release/decisions.jsonl");
    let prefix = fs::read(&path).unwrap();
    result(invoke(
        &env,
        &["--dry-run"],
        &["decision", "supersede", "release", "1", "2"],
    ));
    assert_eq!(fs::read(&path).unwrap(), prefix);
    result(invoke(
        &env,
        &[],
        &["decision", "supersede", "release", "1", "2"],
    ));
    let journal = fs::read(&path).unwrap();
    assert!(journal.starts_with(&prefix));
    assert!(journal.len() > prefix.len());

    let listed = result(invoke(&env, &[], &["decision", "list", "release"]));
    assert_eq!(listed["decisions"][0]["status"], "superseded");
    assert_eq!(listed["decisions"][0]["successor"], 2);
    assert_eq!(listed["decisions"][1]["status"], "active");
    let show = env.cli_raw(&["ledger", "decision", "show", "release", "1"]);
    assert_eq!(show.code, 0, "{}", show.all());
    assert!(show.stdout.contains("superseded by 2"), "{}", show.all());
    assert!(
        show.stdout.contains("Keep the old builder"),
        "{}",
        show.all()
    );
    assert!(
        show.stdout.contains("https://example.org/builders"),
        "{}",
        show.all()
    );
    assert_eq!(
        result(invoke(
            &env,
            &[],
            &["lint", "release", "--decisions", "old-builder"]
        ))["findings"],
        json!([])
    );
    assert_eq!(
        result(invoke(&env, &[], &["verify", "release"]))["decision_records"],
        3
    );
}

#[test]
fn imports_markdown_once_and_shows_decision_references_on_rows() {
    let Some(env) = setup() else { return };
    let import = ["decision", "import", "release", "--", DECISIONS];
    assert_eq!(result(invoke(&env, &["--dry-run"], &import))["added"], 2);
    assert!(!env.adapter_state_dir("ledger").join("ledgers").exists());
    assert_eq!(result(invoke(&env, &[], &import))["added"], 2);
    assert_eq!(result(invoke(&env, &[], &import))["added"], 0);
    let list = result(invoke(
        &env,
        &[],
        &["decision", "list", "release", "--after", "29"],
    ));
    assert_eq!(list["decisions"].as_array().unwrap().len(), 1);
    assert_eq!(list["decisions"][0]["n"], 34);
    assert_eq!(list["decisions"][0]["date"], "2026-11-26");

    let mut item = row("build", 1, 0, RowState::Open);
    item.evidence
        .push(oxidepm_adapter_ledger::evidence::Evidence::Legacy(
            "decision: 34".into(),
        ));
    result(invoke(
        &env,
        &[],
        &["add", "release", &serde_json::to_string(&item).unwrap()],
    ));
    let show = env.cli_raw(&["ledger", "show", "release"]);
    assert_eq!(show.code, 0, "{}", show.all());
    assert!(show.stdout.contains("decision: 34"), "{}", show.all());
    let verify = result(invoke(&env, &[], &["verify", "release"]));
    assert_eq!(verify["records"], 1);
    assert_eq!(verify["decision_records"], 2);
}

#[test]
fn refuses_decision_edits_and_verify_detects_an_edited_line() {
    let Some(env) = setup() else { return };
    result(invoke(
        &env,
        &[],
        &["decision", "import", "release", DECISIONS],
    ));
    let path = env
        .adapter_state_dir("ledger")
        .join("ledgers/release/decisions.jsonl");
    let before = fs::read_to_string(&path).unwrap();
    let edit = env.cli_raw(&["ledger", "decision", "edit", "release", "29", "Changed"]);
    assert_eq!(edit.code, 2, "{}", edit.all());
    let conflicting = env.cli_raw(&[
        "ledger",
        "decision",
        "import",
        "release",
        "35. New\n29. Changed",
    ]);
    assert_eq!(conflicting.code, 2, "{}", conflicting.all());
    assert!(conflicting.stderr.contains("29"), "{}", conflicting.all());
    assert_eq!(fs::read_to_string(&path).unwrap(), before);

    fs::write(
        &path,
        before.replacen("Keep the package index", "Change the package index", 1),
    )
    .unwrap();
    let verify = env.cli_raw(&["ledger", "verify", "release"]);
    assert_eq!(verify.code, 1, "{}", verify.all());
    assert!(
        verify.stderr.contains("decision history line 1"),
        "{}",
        verify.all()
    );
    let first = before.lines().next().unwrap();
    fs::write(&path, format!("{first}\n")).unwrap();
    let verify = env.cli_raw(&["ledger", "verify", "release"]);
    assert_eq!(verify.code, 1, "{}", verify.all());
    assert!(
        verify.stderr.contains("decision history line 2"),
        "{}",
        verify.all()
    );
}

#[test]
fn recovers_an_interrupted_supersession_and_refuses_a_missing_record() {
    let state = tempfile::tempdir().unwrap();
    let store = Store::open(state.path(), "release").unwrap();
    let source = "1. Build the first version.\n2. Build the second version.";
    store.import_decisions(source, false).unwrap();
    let dir = state.path().join("ledgers/release");
    let path = dir.join("decisions.jsonl");
    let prefix = fs::read(&path).unwrap();

    store.supersede_decision(1, 2, false).unwrap();
    let complete = fs::read(&path).unwrap();
    fs::write(&path, &prefix).unwrap();
    assert!(store
        .verify()
        .unwrap_err()
        .to_string()
        .contains("decision history line 3"));

    let fragment = &complete[..prefix.len() + 17];
    fs::write(&path, fragment).unwrap();
    OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(dir.join("decisions.pending"))
        .unwrap()
        .write_all(&complete[prefix.len()..])
        .unwrap();

    assert!(store
        .verify()
        .unwrap_err()
        .to_string()
        .contains("incomplete record"));
    assert_eq!(fs::read(&path).unwrap(), fragment);
    assert_eq!(store.import_decisions(source, false).unwrap(), 0);
    assert_eq!(fs::read(&path).unwrap(), complete);
    assert_eq!(store.verify().unwrap(), (0, 3));
    assert_eq!(
        store.read_decisions().unwrap().get(1).unwrap().successor,
        Some(2)
    );
}
