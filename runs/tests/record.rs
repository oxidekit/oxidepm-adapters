use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;

use oxidepm_adapter_runs::caps::Caps;
use oxidepm_adapter_runs::record::{Identity, State, Store};
use serde_json::{json, Value};

fn identity(id: &str, campaign: &str) -> Identity {
    Identity {
        run_id: id.into(),
        verb: "noop".into(),
        campaign: campaign.into(),
        scope_hash: "s".repeat(64),
        source_id: Some("abc123".into()),
        tree_hash: None,
        caps: Caps::new(Some(5), None).unwrap(),
    }
}

#[test]
fn records_are_numbered_and_chained() {
    let state = tempfile::tempdir().unwrap();
    let store = Store::open(state.path()).unwrap();
    let a = store
        .append(&identity("a", "soak"), State::Running, Value::Null)
        .unwrap();
    let b = store
        .append(&identity("a", "soak"), State::Passed, json!({"x": 1}))
        .unwrap();
    assert_eq!((a.seq, b.seq), (1, 2));
    assert_eq!(b.prev.len(), 64);
    assert_ne!(a.prev, b.prev);
    assert_eq!(store.verify().unwrap(), 2);
}

#[test]
fn the_record_survives_a_restart_and_goes_on_in_sequence() {
    let state = tempfile::tempdir().unwrap();
    {
        let store = Store::open(state.path()).unwrap();
        store
            .append(&identity("a", "soak"), State::Passed, Value::Null)
            .unwrap();
    }
    let store = Store::open(state.path()).unwrap();
    assert_eq!(store.records().unwrap().len(), 1);
    let next = store
        .append(&identity("b", "soak"), State::Passed, Value::Null)
        .unwrap();
    assert_eq!(next.seq, 2);
    assert_eq!(store.verify().unwrap(), 2);
}

#[test]
fn an_edited_or_removed_line_breaks_the_chain() {
    let state = tempfile::tempdir().unwrap();
    let store = Store::open(state.path()).unwrap();
    for id in ["a", "b", "c"] {
        store
            .append(&identity(id, "soak"), State::Passed, Value::Null)
            .unwrap();
    }
    let path = state.path().join("runs/records.jsonl");
    let text = fs::read_to_string(&path).unwrap();
    fs::write(
        &path,
        text.replacen("\"campaign\":\"soak\"", "\"campaign\":\"fuzz\"", 1),
    )
    .unwrap();
    assert!(store
        .verify()
        .unwrap_err()
        .to_string()
        .contains("chain break"));

    fs::write(&path, &text).unwrap();
    assert_eq!(store.verify().unwrap(), 3);
    let without_middle: String = text
        .lines()
        .enumerate()
        .filter(|(i, _)| *i != 1)
        .map(|(_, l)| format!("{l}\n"))
        .collect();
    fs::write(&path, without_middle).unwrap();
    assert!(store
        .verify()
        .unwrap_err()
        .to_string()
        .contains("sequence break"));
}

#[test]
fn a_write_cut_short_by_a_crash_is_skipped_and_closed_off() {
    let state = tempfile::tempdir().unwrap();
    let store = Store::open(state.path()).unwrap();
    store
        .append(&identity("a", "soak"), State::Passed, Value::Null)
        .unwrap();
    let path = state.path().join("runs/records.jsonl");
    OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(b"{\"seq\":2,\"pr")
        .unwrap();
    assert_eq!(store.records().unwrap().len(), 1);
    drop(store);
    let store = Store::open(state.path()).unwrap();
    store
        .append(&identity("b", "soak"), State::Passed, Value::Null)
        .unwrap();
    let lines = fs::read_to_string(&path).unwrap().lines().count();
    assert_eq!(lines, 2);
    assert_eq!(store.verify().unwrap(), 2);
}

#[test]
fn files_and_directories_are_private() {
    let state = tempfile::tempdir().unwrap();
    let store = Store::open(state.path()).unwrap();
    store
        .append(&identity("a", "soak"), State::Passed, Value::Null)
        .unwrap();
    let dir = fs::metadata(state.path().join("runs"))
        .unwrap()
        .permissions()
        .mode();
    let file = fs::metadata(state.path().join("runs/records.jsonl"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(dir & 0o077, 0);
    assert_eq!(file & 0o077, 0);
}

#[test]
fn a_record_file_that_others_can_read_is_refused() {
    let state = tempfile::tempdir().unwrap();
    Store::open(state.path()).unwrap();
    let path = state.path().join("runs/records.jsonl");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(Store::open(state.path()).is_err());
}

#[test]
fn runs_fold_to_their_last_record_latest_first() {
    let state = tempfile::tempdir().unwrap();
    let store = Store::open(state.path()).unwrap();
    store
        .append(&identity("a", "soak"), State::Running, Value::Null)
        .unwrap();
    store
        .append(&identity("b", "fuzz"), State::Running, Value::Null)
        .unwrap();
    store
        .append(&identity("a", "soak"), State::Passed, Value::Null)
        .unwrap();
    let runs = store.runs(None).unwrap();
    assert_eq!(runs.len(), 2);
    assert_eq!(runs[0].run.run_id, "a");
    assert_eq!(runs[0].state, State::Passed);
    assert_eq!(runs[1].state, State::Running);
    assert_eq!(store.runs(Some("fuzz")).unwrap().len(), 1);
    assert_eq!(store.history("a").unwrap().len(), 2);
}

#[test]
fn open_stores_append_to_the_same_chain() {
    let state = tempfile::tempdir().unwrap();
    let first = Store::open(state.path()).unwrap();
    let second = Store::open(state.path()).unwrap();
    first
        .append(&identity("a", "one"), State::Running, Value::Null)
        .unwrap();
    second
        .append(&identity("b", "two"), State::Passed, Value::Null)
        .unwrap();
    first
        .append(&identity("a", "one"), State::Passed, Value::Null)
        .unwrap();
    assert_eq!(second.verify().unwrap(), 3);
}

#[test]
fn torn_write_recovery_truncates_partial_line_and_keeps_chain_valid() {
    let state = tempfile::tempdir().unwrap();
    let store = Store::open(state.path()).unwrap();
    store
        .append(&identity("a", "soak"), State::Passed, Value::Null)
        .unwrap();
    let path = state.path().join("runs/records.jsonl");
    OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(b"{\"seq\":2,\"partial")
        .unwrap();
    drop(store);

    let store = Store::open(state.path()).unwrap();
    let second = store
        .append(&identity("b", "soak"), State::Passed, Value::Null)
        .unwrap();
    assert_eq!(second.seq, 2);
    assert_eq!(store.verify().unwrap(), 2);
    assert_eq!(fs::read_to_string(&path).unwrap().lines().count(), 2);

    // A torn first record with no newline at all is truncated back to offset 0.
    let first_state = tempfile::tempdir().unwrap();
    Store::open(first_state.path()).unwrap();
    let first_path = first_state.path().join("runs/records.jsonl");
    OpenOptions::new()
        .append(true)
        .open(&first_path)
        .unwrap()
        .write_all(b"{\"seq\":1,\"cut")
        .unwrap();
    let first_store = Store::open(first_state.path()).unwrap();
    let first = first_store
        .append(&identity("first", "soak"), State::Passed, Value::Null)
        .unwrap();
    assert_eq!(first.seq, 1);
    assert_eq!(first_store.verify().unwrap(), 1);
    assert_eq!(fs::read_to_string(&first_path).unwrap().lines().count(), 1);
}
