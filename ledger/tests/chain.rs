mod common;

use std::fs;
use std::sync::Barrier;

use common::{add_gate, gate, row};
use oxidepm_adapter_ledger::{Change, RowState, Store};
use sha2::{Digest, Sha256};

#[test]
fn verify_names_the_first_edited_line_including_a_tail_edit() {
    let state = tempfile::tempdir().unwrap();
    let store = Store::open(state.path(), "release").unwrap();
    for id in ["first", "second", "third"] {
        let mut item = row(id, 1, 1, RowState::Running);
        add_gate(&mut item, "initial");
        store.change(Change::Add(item), false).unwrap();
    }
    let path = state.path().join("ledgers/release/history.jsonl");
    let original = fs::read_to_string(&path).unwrap();
    let lines: Vec<_> = original.lines().collect();
    let edited = |line: &str| line.replace("Build the test fixture", "Edited");
    fs::write(
        &path,
        format!("{}\n{}\n{}\n", lines[0], edited(lines[1]), edited(lines[2])),
    )
    .unwrap();
    assert!(store.read().unwrap_err().to_string().contains("line 2"));
    fs::write(
        &path,
        format!("{}\n{}\n{}\n", lines[0], lines[1], edited(lines[2])),
    )
    .unwrap();
    assert!(store.read().unwrap_err().to_string().contains("line 3"));
    fs::write(&path, format!("{}\n{}\n", lines[0], lines[1])).unwrap();
    assert!(store.read().unwrap_err().to_string().contains("line 3"));
    fs::write(&path, original).unwrap();
    assert_eq!(store.read().unwrap().records.len(), 3);
}

#[test]
fn undo_appends_and_restores_the_previous_row() {
    let state = tempfile::tempdir().unwrap();
    let store = Store::open(state.path(), "release").unwrap();
    let mut original = row("first", 2, 1, RowState::Running);
    add_gate(&mut original, "initial");
    let mut updated = original.clone();
    updated.steps = 4;
    add_gate(&mut updated, "updated");
    updated.detail_private = "build notes".into();
    store.change(Change::Add(original.clone()), false).unwrap();
    store.change(Change::Set(updated), false).unwrap();
    store
        .change(Change::Add(row("second", 1, 0, RowState::Open)), false)
        .unwrap();

    let path = state.path().join("ledgers/release/history.jsonl");
    let prefix = fs::read(&path).unwrap();
    store
        .change(
            Change::UndoWithEvidence("first".into(), gate("revert")),
            false,
        )
        .unwrap();
    let all = fs::read(&path).unwrap();
    assert!(all.starts_with(&prefix));
    let previous_line = prefix
        .split_inclusive(|byte| *byte == b'\n')
        .next_back()
        .unwrap();
    let undo: serde_json::Value = serde_json::from_slice(&all[prefix.len()..]).unwrap();
    assert_eq!(
        undo["entry"]["previous_sha256"],
        format!("{:x}", Sha256::digest(previous_line))
    );
    assert_eq!(undo["entry"]["operation"], "undo");
    let view = store.read().unwrap();
    assert_eq!(view.records.len(), 4);
    assert_eq!(view.snapshot.rows["first"], original);

    store
        .change(
            Change::UndoWithEvidence("first".into(), gate("remove")),
            false,
        )
        .unwrap();
    let view = store.read().unwrap();
    assert!(!view.snapshot.rows.contains_key("first"));
    assert!(view.snapshot.rows.contains_key("second"));
    assert_eq!(view.records.len(), 5);
    assert!(store.change(Change::Undo("first".into()), false).is_err());
}

#[test]
fn concurrent_writers_keep_all_rows_in_one_chain() {
    let state = tempfile::tempdir().unwrap();
    let workers = 8;
    let barrier = Barrier::new(workers);
    std::thread::scope(|scope| {
        for worker in 0..workers {
            let store = Store::open(state.path(), "release").unwrap();
            let barrier = &barrier;
            scope.spawn(move || {
                barrier.wait();
                for job in 0..8 {
                    let id = format!("worker-{worker}-job-{job}");
                    store
                        .change(Change::Add(row(&id, 1, 0, RowState::Open)), false)
                        .unwrap();
                }
            });
        }
    });
    let view = Store::open(state.path(), "release")
        .unwrap()
        .read()
        .unwrap();
    assert_eq!(view.snapshot.rows.len(), workers * 8);
    assert_eq!(view.records.len(), workers * 8);
}

#[test]
fn a_writer_finishes_an_interrupted_append_from_its_staged_line() {
    let state = tempfile::tempdir().unwrap();
    let store = Store::open(state.path(), "release").unwrap();
    store
        .change(Change::Add(row("first", 1, 0, RowState::Open)), false)
        .unwrap();
    let base = state.path().join("ledgers/release");
    let journal = base.join("history.jsonl");
    let prefix = fs::read(&journal).unwrap();
    let previous_current = fs::read(base.join("current.json")).unwrap();

    store
        .change(Change::Add(row("second", 1, 0, RowState::Open)), false)
        .unwrap();
    let complete = fs::read(&journal).unwrap();
    fs::write(base.join("current.json"), previous_current).unwrap();
    fs::write(&journal, &complete[..prefix.len() + 17]).unwrap();
    let pending = base.join("history.pending");
    fs::write(&pending, &complete[prefix.len()..]).unwrap();
    fs::set_permissions(
        &pending,
        std::os::unix::fs::PermissionsExt::from_mode(0o600),
    )
    .unwrap();

    assert!(store.read().unwrap_err().to_string().contains("line 2"));
    assert_eq!(fs::read(&journal).unwrap(), complete[..prefix.len() + 17]);
    store
        .change(Change::Add(row("third", 1, 0, RowState::Open)), false)
        .unwrap();
    assert!(fs::read(&journal).unwrap().starts_with(&complete));
    assert_eq!(store.read().unwrap().records.len(), 3);
}
