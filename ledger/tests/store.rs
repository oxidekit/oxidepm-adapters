mod common;

use common::{add_gate, row};
use oxidepm_adapter_ledger::{Row, RowState};
use serde_json::json;

#[test]
fn row_validation_checks_id_weight_and_steps() {
    assert!(row("job-1", u32::MAX, 10, RowState::Done)
        .validate()
        .is_ok());
    for invalid in [
        row("job-1", 1, 11, RowState::Running),
        row("job-1", 0, 1, RowState::Open),
        row("job/1", 1, 1, RowState::Running),
    ] {
        assert!(invalid.validate().is_err(), "{invalid:?}");
    }
}

#[test]
fn row_json_requires_known_fields_and_states() {
    let value = serde_json::to_value(row("job", 1, 1, RowState::Running)).unwrap();
    let mut invalid = value.clone();
    invalid["unknown"] = json!(true);
    assert!(serde_json::from_value::<Row>(invalid).is_err());
    let mut invalid = value.clone();
    invalid.as_object_mut().unwrap().remove("evidence");
    assert!(serde_json::from_value::<Row>(invalid).is_err());
    let mut invalid = value;
    invalid["state"] = json!("pending");
    assert!(serde_json::from_value::<Row>(invalid).is_err());
}

use std::fs;
use std::os::unix::fs::PermissionsExt;

use oxidepm_adapter_ledger::{Change, Store};

#[test]
fn writes_private_versioned_files_and_reopens_them() {
    let state = tempfile::tempdir().unwrap();
    let store = Store::open(state.path(), "release").unwrap();
    let mut original = row("build", 5, 3, RowState::Running);
    add_gate(&mut original, "initial");
    assert!(store.read().unwrap().snapshot.rows.is_empty());
    assert!(!state.path().join("ledgers").exists());
    store.change(Change::Add(original.clone()), false).unwrap();

    let base = state.path().join("ledgers/release");
    for directory in [
        state.path().join("ledgers"),
        base.clone(),
        base.join("roads"),
    ] {
        assert_eq!(
            fs::metadata(directory).unwrap().permissions().mode() & 0o777,
            0o700
        );
    }
    for file in [
        "current.json",
        "history.jsonl",
        "roads/1.json",
        "ledger.lock",
    ] {
        assert_eq!(
            fs::metadata(base.join(file)).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    let current: serde_json::Value =
        serde_json::from_slice(&fs::read(base.join("current.json")).unwrap()).unwrap();
    assert_eq!(current["schema_version"], 1);
    assert_eq!(current["road_version"], 1);
    assert_eq!(current["history_len"], 1);
    let road: serde_json::Value =
        serde_json::from_slice(&fs::read(base.join("roads/1.json")).unwrap()).unwrap();
    assert_eq!(road["version"], 1);
    let reopened = Store::open(state.path(), "release")
        .unwrap()
        .read()
        .unwrap();
    assert_eq!(reopened.snapshot.rows["build"], original);
    assert_eq!(reopened.snapshot.percent(), 30);
    assert!(Store::open(state.path(), "other")
        .unwrap()
        .read()
        .unwrap()
        .snapshot
        .rows
        .is_empty());
}

#[test]
fn invalid_and_previewed_changes_leave_the_ledger_unchanged() {
    let state = tempfile::tempdir().unwrap();
    assert!(Store::open(state.path(), "bad/name").is_err());
    let store = Store::open(state.path(), "release").unwrap();
    let mut original = row("build", 5, 1, RowState::Running);
    add_gate(&mut original, "initial");
    assert!(store.change(Change::Set(original.clone()), false).is_err());
    assert!(store
        .change(Change::Add(row("new", 1, 11, RowState::Running)), false)
        .is_err());
    store.change(Change::Add(original.clone()), true).unwrap();
    assert!(!state.path().join("ledgers").exists());

    store.change(Change::Add(original.clone()), false).unwrap();
    assert!(store.change(Change::Add(original.clone()), false).is_err());
    let mut preview = original.clone();
    preview.steps = 2;
    add_gate(&mut preview, "preview");
    store.change(Change::Set(preview), true).unwrap();
    assert_eq!(store.read().unwrap().snapshot.rows["build"], original);
    assert_eq!(store.read().unwrap().records.len(), 1);
}

#[test]
fn replays_newer_history_when_the_snapshot_is_stale() {
    let state = tempfile::tempdir().unwrap();
    let store = Store::open(state.path(), "release").unwrap();
    let mut row = row("build", 1, 1, RowState::Running);
    add_gate(&mut row, "initial");
    store.change(Change::Add(row.clone()), false).unwrap();
    let current = state.path().join("ledgers/release/current.json");
    let stale = fs::read(&current).unwrap();
    row.steps = 2;
    add_gate(&mut row, "second");
    store.change(Change::Set(row.clone()), false).unwrap();
    fs::write(&current, stale).unwrap();

    let reopened = Store::open(state.path(), "release").unwrap();
    assert_eq!(reopened.read().unwrap().snapshot.rows["build"], row);
    row.steps = 3;
    add_gate(&mut row, "third");
    reopened.change(Change::Set(row.clone()), false).unwrap();
    let saved: serde_json::Value = serde_json::from_slice(&fs::read(current).unwrap()).unwrap();
    assert_eq!(saved["history_len"], 3);
    assert_eq!(saved["rows"]["build"]["steps"], 3);
}
