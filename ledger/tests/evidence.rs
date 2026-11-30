mod common;

use std::fs;
use std::os::unix::fs::PermissionsExt;

use common::row;
use oxidepm_adapter_ledger::evidence::{Evidence, EvidenceLink, Verification};
use oxidepm_adapter_ledger::{Change, RowState, Store};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

fn evidence(value: Value) -> Evidence {
    serde_json::from_value(value).unwrap()
}

#[test]
fn refuses_a_step_change_without_evidence() {
    let state = tempfile::tempdir().unwrap();
    let store = Store::open(state.path(), "release").unwrap();
    let mut item = row("build", 1, 0, RowState::Open);
    store.change(Change::Add(item.clone()), false).unwrap();

    item.steps = 1;
    let error = store.change(Change::Set(item), false).unwrap_err();
    assert!(error.to_string().contains("evidence"), "{error}");
    let ledger = store.read().unwrap();
    assert_eq!(ledger.snapshot.rows["build"].steps, 0);
    assert_eq!(ledger.records.len(), 1);
}

#[test]
fn decision_evidence_must_resolve_in_the_same_ledger() {
    let state = tempfile::tempdir().unwrap();
    let store = Store::open(state.path(), "release").unwrap();
    let other = Store::open(state.path(), "other").unwrap();
    let add_decision = |store: &Store| {
        store
            .add_decision(
                "2026-11-26".into(),
                "Build with the signed packages".into(),
                Vec::new(),
                Vec::new(),
                false,
            )
            .unwrap()
    };
    let decision = add_decision(&other);
    let mut item = row("build", 1, 0, RowState::Open);
    store.change(Change::Add(item.clone()), false).unwrap();
    item.steps = 1;
    item.evidence
        .push(evidence(json!({"kind": "decision", "ref": "1"})));
    let error = store.change(Change::Set(item.clone()), false).unwrap_err();
    assert!(error.to_string().contains("no decision with number 1"));
    assert_eq!(store.verify().unwrap(), (1, 0));

    assert_eq!(add_decision(&store), decision);
    let preview = store.change(Change::Set(item.clone()), true).unwrap();
    assert_eq!(
        preview.entry.after.unwrap().evidence,
        [evidence(json!({
            "kind": "decision", "ref": "1", "verification": "verified"
        }))]
    );
    item.evidence[0] = evidence(json!({
        "kind": "decision", "ref": "1", "checksum": "a".repeat(64)
    }));
    let error = store.change(Change::Set(item.clone()), false).unwrap_err();
    assert!(error.to_string().contains("checksum mismatch"));
    assert_eq!(store.verify().unwrap(), (1, 1));

    let checksum = format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&decision).unwrap())
    );
    item.evidence[0] = evidence(json!({
        "kind": "decision", "ref": "1", "checksum": checksum
    }));
    let record = store.change(Change::Set(item), false).unwrap();
    let row = record.entry.after.unwrap();
    assert_eq!(
        row.evidence,
        [evidence(json!({
            "kind": "decision", "ref": "1", "checksum": checksum, "verification": "verified"
        }))]
    );
    assert_eq!(store.read().unwrap().snapshot.rows["build"], row);
}

#[test]
fn external_evidence_requires_a_checksum_and_records_its_verification_status() {
    let state = tempfile::tempdir().unwrap();
    let store = Store::open(state.path(), "release").unwrap();
    let mut item = row("build", 1, 0, RowState::Open);
    store.change(Change::Add(item.clone()), false).unwrap();
    for (steps, kind) in (1..).zip(["commit", "gate", "manifest"]) {
        item.steps = steps;
        let mut link = json!({"kind": kind, "ref": "local-fixture"});
        item.evidence.push(evidence(link.clone()));
        let error = store.change(Change::Set(item.clone()), false).unwrap_err();
        assert!(error.to_string().contains("requires a SHA-256 checksum"));
        link["checksum"] = json!("x".repeat(64));
        *item.evidence.last_mut().unwrap() = evidence(link.clone());
        let error = store.change(Change::Set(item.clone()), false).unwrap_err();
        assert!(error
            .to_string()
            .contains("checksum must be 64 SHA-256 hex digits"));
        link["checksum"] = json!("A".repeat(64));
        link["verification"] = json!("verified");
        *item.evidence.last_mut().unwrap() = evidence(link.clone());
        item = store
            .change(Change::Set(item), false)
            .unwrap()
            .entry
            .after
            .unwrap();
        link["checksum"] = json!("a".repeat(64));
        link["verification"] = json!("unverified: outside the grant");
        assert_eq!(item.evidence.last(), Some(&evidence(link)));
    }
    assert_eq!(store.read().unwrap().snapshot.rows["build"].steps, 3);
}

#[test]
fn evidence_is_required_for_initial_progress_completion_and_progress_undo() {
    let state = tempfile::tempdir().unwrap();
    let store = Store::open(state.path(), "release").unwrap();
    let fail = |change| {
        let error = store.change(change, false).unwrap_err();
        assert!(error.to_string().contains("evidence"), "{error}");
    };
    fail(Change::Add(row("build", 1, 1, RowState::Running)));
    let mut item = row("build", 1, 0, RowState::Open);
    store.change(Change::Add(item.clone()), false).unwrap();
    item.state = RowState::Done;
    fail(Change::Set(item.clone()));
    common::add_gate(&mut item, "completion");
    store.change(Change::Set(item), false).unwrap();
    fail(Change::Undo("build".into()));
    let link: EvidenceLink = serde_json::from_value(json!({
        "kind": "gate", "ref": "revert", "checksum": "b".repeat(64)
    }))
    .unwrap();
    let record = store
        .change(Change::UndoWithEvidence("build".into(), link), false)
        .unwrap();
    assert_eq!(
        record.entry.evidence.unwrap().verification,
        Some(Verification::OutsideGrant)
    );
    let restored = &store.read().unwrap().snapshot.rows["build"];
    assert_eq!(restored.state, RowState::Open);
    assert!(restored.evidence.is_empty());
}

#[test]
fn existing_history_with_string_evidence_still_verifies() {
    let state = tempfile::tempdir().unwrap();
    let store = Store::open(state.path(), "release").unwrap();
    store
        .change(Change::Add(row("build", 1, 0, RowState::Open)), false)
        .unwrap();
    let base = state.path().join("ledgers/release");
    fs::remove_file(base.join("current.json")).unwrap();
    let entry = concat!(
        r#"{"sequence":1,"previous_sha256":null,"operation":"add","row_id":"build","before":null,"after":{"#,
        r#""id":"build","title":"Build the test fixture","group":"Release","stage":"Build","weight":1,"steps":1,"#,
        r#""state":"running","detail_public":"","detail_private":"","locked":false,"updated_by":"operator","#,
        r#""updated_at":1,"depends_on":[],"evidence":["decision: 34"],"feeder":null,"last_moved":null}}"#
    );
    let checksum = format!("{:x}", Sha256::digest(entry.as_bytes()));
    let path = base.join("history.jsonl");
    fs::write(
        &path,
        format!("{{\"entry\":{entry},\"sha256\":\"{checksum}\"}}\n"),
    )
    .unwrap();
    assert_eq!(
        fs::metadata(path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(store.verify().unwrap(), (1, 0));

    let mut item = store.read().unwrap().snapshot.rows.remove("build").unwrap();
    item.detail_public = "Packaging started".into();
    store.change(Change::Set(item.clone()), false).unwrap();
    item.steps = 2;
    let err = store.change(Change::Set(item), false).unwrap_err();
    assert!(err.to_string().contains("requires a new evidence link"));
    assert_eq!(store.verify().unwrap(), (2, 0));
}
