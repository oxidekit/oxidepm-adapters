#[path = "common/service.rs"]
mod service;

mod common;

use oxidepm_adapter_ledger::{stale, Change, RowState, Store};
use serde_json::json;

const DAY_MS: u64 = 86_400_000;

#[test]
fn stale_list_uses_the_clock_and_each_rows_threshold() {
    let state = tempfile::tempdir().unwrap();
    let start = 50 * DAY_MS;
    let now = start + 7 * DAY_MS;
    let release = Store::open(state.path(), "release").unwrap();
    let default = |id| {
        let mut row = common::row(id, 1, 0, RowState::Open);
        row.updated_at = start;
        row
    };
    let mut short = default("short");
    short.last_moved = Some(now - DAY_MS);
    short.stale_after_days = Some(1);
    let mut long = default("long");
    long.stale_after_days = Some(8);
    let mut future = default("future");
    future.last_moved = Some(now + DAY_MS);
    let mut touched = default("build");
    for row in [short, long, future, touched.clone()] {
        release.change(Change::Add(row), false).unwrap();
    }
    touched.updated_at = now;
    touched.title = "Update the notes".into();
    release.change(Change::Set(touched), false).unwrap();
    Store::open(state.path(), "work")
        .unwrap()
        .change(Change::Add(default("compile")), false)
        .unwrap();

    let early = stale::list(state.path(), None, None, now - 1).unwrap();
    assert!(early.rows.is_empty());
    let at_threshold = stale::list(state.path(), None, None, now).unwrap();
    let cursors: Vec<_> = at_threshold.rows.iter().map(|row| row.cursor()).collect();
    assert_eq!(cursors, ["release/build", "release/short", "work/compile"]);
    assert_eq!(at_threshold.rows[0].last_moved, start);
    assert_eq!(at_threshold.rows[1].stale_after_days, 1);
    let after = stale::list(state.path(), Some("release"), Some("release/build"), now).unwrap();
    assert_eq!(after.rows, at_threshold.rows[1..2]);
}

#[test]
fn undoing_progress_restarts_the_stale_clock() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path(), "release").unwrap();
    let mut row = common::row("build", 1, 0, RowState::Open);
    row.stale_after_days = Some(1);
    let original = store.change(Change::Add(row.clone()), false).unwrap();
    row.steps = 1;
    common::add_gate(&mut row, "build");
    store.change(Change::Set(row), false).unwrap();
    let undo = store
        .change(
            Change::UndoWithEvidence("build".into(), common::gate("undo")),
            false,
        )
        .unwrap();
    assert_eq!(undo.entry.after, original.entry.after);

    let moved = undo.entry.moved_at.unwrap();
    let fresh = stale::list(dir.path(), None, None, moved + DAY_MS - 1).unwrap();
    assert!(fresh.rows.is_empty());
    let stale = stale::list(dir.path(), None, None, moved + DAY_MS).unwrap();
    assert_eq!(stale.rows[0].last_moved, moved);
}

#[test]
fn stale_rows_appear_in_show_and_the_stale_list() {
    let Some(env) = service::setup() else { return };
    let mut item = common::row("build", 1, 0, RowState::Open);
    item.last_moved = Some(1);
    let waiting = serde_json::to_string(&item).unwrap();
    service::result(service::invoke(&env, &[], &["add", "release", &waiting]));

    let show = service::result(service::invoke(&env, &[], &["show", "release"]));
    assert_eq!(show["stale_rows"][0]["id"], "build");
    assert!(env
        .cli_raw(&["ledger", "show", "release"])
        .stdout
        .contains("[stale]"));
    let stale = service::result(service::invoke(&env, &[], &["stale"]));
    assert_eq!(stale["rows"][0]["ledger"], "release");
    assert_eq!(stale["rows"][0]["id"], "build");
    assert!(env
        .cli_raw(&["ledger", "stale"])
        .stdout
        .contains("release/build"));

    item.steps = 1;
    common::add_gate(&mut item, "package");
    let moved = serde_json::to_string(&item).unwrap();
    service::result(service::invoke(&env, &[], &["set", "release", &moved]));
    let stale = service::result(service::invoke(&env, &[], &["stale", "release"]));
    assert_eq!(stale["rows"], json!([]));
}
