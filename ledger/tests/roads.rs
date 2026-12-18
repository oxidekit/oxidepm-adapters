#[path = "common/service.rs"]
mod service;

mod common;

use oxidepm_adapter_ledger::roads::RoadRequest;
use oxidepm_adapter_ledger::{Change, Row, RowState, Store};
use oxidepm_adapter_proto::messages::ActorView;
use serde_json::json;

fn human() -> ActorView {
    ActorView {
        class: "human".into(),
        label: "operator".into(),
    }
}

fn agent() -> ActorView {
    ActorView {
        class: "ai".into(),
        label: "builder".into(),
    }
}

fn done_row(id: &str) -> Row {
    let mut row = common::row(id, 1, 10, RowState::Done);
    common::add_gate(&mut row, id);
    row
}

/// Ten finished rows and four open rows of weight 1 make 71%.
fn seeded(store: &Store) {
    for n in 0..10 {
        store
            .change(Change::Add(done_row(&format!("done{n}"))), false)
            .unwrap();
    }
    for n in 0..4 {
        let row = common::row(&format!("open{n}"), 1, 0, RowState::Open);
        store.change(Change::Add(row), false).unwrap();
    }
}

fn redraw() -> RoadRequest {
    RoadRequest {
        reason: "The scope was redrawn after review".into(),
        rows: Some(vec![
            common::row("alpha", 4, 0, RowState::Open),
            common::row("beta", 4, 0, RowState::Open),
            common::row("gamma", 5, 0, RowState::Open),
        ]),
    }
}

#[test]
fn a_redraw_records_the_fall_from_71_to_43_with_its_reason() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path(), "release").unwrap();
    seeded(&store);
    assert_eq!(store.read().unwrap().snapshot.percent(), 71);

    let record = store.road_new(redraw(), false, &human()).unwrap();
    let road = record.entry.road.as_ref().unwrap();
    assert_eq!((road.before_percent, road.after_percent), (71, 43));
    assert_eq!(road.reason, "The scope was redrawn after review");
    assert_eq!(road.approved_by, "human:operator");
    assert_eq!((road.from_version, road.to_version), (1, 2));
    assert_eq!((road.finished_before, road.finished_after), (0, 10));
    assert_eq!(road.archived_rows.len(), 14);

    let ledger = store.read().unwrap();
    assert_eq!(ledger.snapshot.percent(), 43);
    assert_eq!(ledger.snapshot.road_version, 2);
    assert_eq!(ledger.snapshot.rows.len(), 3);
    let jump = ledger.road_jump().unwrap();
    assert_eq!((jump.before_percent, jump.after_percent), (71, 43));
    store.verify().unwrap();
}

#[test]
fn open_rows_carry_over_when_no_rows_are_given() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path(), "release").unwrap();
    seeded(&store);
    let request = RoadRequest {
        reason: "Fold the finished work".into(),
        rows: None,
    };
    store.road_new(request, false, &human()).unwrap();
    let ledger = store.read().unwrap();
    assert_eq!(ledger.snapshot.rows.len(), 4);
    assert_eq!(ledger.snapshot.finished_rows, 10);
    assert_eq!(ledger.snapshot.percent(), 71);
}

#[test]
fn a_road_without_a_reason_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path(), "release").unwrap();
    seeded(&store);
    for reason in ["", "   \n"] {
        let mut request = redraw();
        request.reason = reason.into();
        let error = store.road_new(request, false, &human()).unwrap_err();
        assert!(error.to_string().contains("reason"), "{error}");
    }
    assert_eq!(store.read().unwrap().snapshot.road_version, 1);
}

#[test]
fn only_a_human_may_start_or_undo_a_road() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path(), "release").unwrap();
    seeded(&store);
    let denied = store.road_new(redraw(), false, &agent()).unwrap_err();
    assert_eq!(denied.kind(), std::io::ErrorKind::PermissionDenied);
    store.road_new(redraw(), false, &human()).unwrap();
    let denied = store.road_undo(false, &agent()).unwrap_err();
    assert_eq!(denied.kind(), std::io::ErrorKind::PermissionDenied);
}

#[test]
fn undo_restores_the_old_road_and_appends_a_record() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path(), "release").unwrap();
    seeded(&store);
    let before = store.read().unwrap().snapshot;
    store.road_new(redraw(), false, &human()).unwrap();
    let undo = store.road_undo(false, &human()).unwrap();
    assert_eq!(undo.entry.sequence, before.history_len + 2);

    let after = store.read().unwrap();
    assert_eq!(after.snapshot.rows, before.rows);
    assert_eq!(after.snapshot.road_version, 1);
    assert_eq!(after.snapshot.finished_rows, 0);
    assert_eq!(after.snapshot.percent(), 71);
    assert!(after.road_jump().is_none());
    assert_eq!(after.records.len() as u64, before.history_len + 2);
    store.verify().unwrap();

    let again = store.road_undo(false, &human()).unwrap_err();
    assert!(
        again.to_string().contains("latest road creation"),
        "{again}"
    );
    // The restored road accepts further changes and row undo.
    let row = common::row("open0", 1, 0, RowState::Open);
    let mut changed = row.clone();
    changed.title = "Renamed".into();
    store.change(Change::Set(changed), false).unwrap();
    store.change(Change::Undo(row.id.clone()), false).unwrap();
}

#[test]
fn a_road_cannot_be_undone_after_the_new_road_changed() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path(), "release").unwrap();
    seeded(&store);
    store.road_new(redraw(), false, &human()).unwrap();
    let mut row = common::row("alpha", 4, 0, RowState::Open);
    row.title = "Renamed".into();
    store.change(Change::Set(row.clone()), false).unwrap();
    assert!(store.road_undo(false, &human()).is_err());
    // A row change cannot be undone across the road boundary.
    store.change(Change::Undo(row.id.clone()), false).unwrap();
    let error = store.change(Change::Undo(row.id), false).unwrap_err();
    assert!(error.to_string().contains("no change to undo"), "{error}");
}

#[test]
fn dry_run_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path(), "release").unwrap();
    seeded(&store);
    let before = store.read().unwrap().snapshot;
    let record = store.road_new(redraw(), true, &human()).unwrap();
    assert_eq!(record.entry.road.unwrap().after_percent, 43);
    assert_eq!(store.read().unwrap().snapshot, before);
}

#[test]
fn new_rows_with_progress_need_evidence_and_no_row_may_start_done() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path(), "release").unwrap();
    seeded(&store);
    let mut request = redraw();
    request.rows.as_mut().unwrap()[0].steps = 3;
    assert!(store.road_new(request, false, &human()).is_err());
    let mut request = redraw();
    request.rows.as_mut().unwrap()[0] = done_row("alpha");
    assert!(store.road_new(request, false, &human()).is_err());
    let mut request = redraw();
    common::add_gate(&mut request.rows.as_mut().unwrap()[0], "alpha");
    request.rows.as_mut().unwrap()[0].steps = 3;
    store.road_new(request, false, &human()).unwrap();
    assert_eq!(store.read().unwrap().snapshot.rows["alpha"].steps, 3);
}

#[test]
fn a_dependency_cycle_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path(), "release").unwrap();
    let mut a = common::row("a", 1, 0, RowState::Open);
    a.depends_on = vec!["b".into()];
    store.change(Change::Add(a.clone()), false).unwrap();
    let mut b = common::row("b", 1, 0, RowState::Open);
    b.depends_on = vec!["c".into()];
    store.change(Change::Add(b.clone()), false).unwrap();
    let mut c = common::row("c", 1, 0, RowState::Open);
    c.depends_on = vec!["a".into()];
    let error = store.change(Change::Add(c.clone()), false).unwrap_err();
    assert!(error.to_string().contains("cycle"), "{error}");
    c.depends_on = vec!["c".into()];
    assert!(store.change(Change::Add(c.clone()), false).is_err());
    c.depends_on.clear();
    store.change(Change::Add(c.clone()), false).unwrap();
    c.depends_on = vec!["a".into()];
    assert!(store.change(Change::Set(c), false).is_err());
    assert_eq!(store.read().unwrap().snapshot.history_len, 3);
}

#[test]
fn a_tampered_road_record_is_detected() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path(), "release").unwrap();
    seeded(&store);
    store.road_new(redraw(), false, &human()).unwrap();
    let path = dir.path().join("ledgers/release/history.jsonl");
    let text = std::fs::read_to_string(&path).unwrap();
    std::fs::write(
        &path,
        text.replace("redrawn after review", "redrawn after a review"),
    )
    .unwrap();
    assert!(store.verify().is_err());
}

#[test]
fn the_service_starts_a_road_and_blocks_stage_close_on_open_dependencies() {
    let Some(env) = service::setup() else { return };
    let mut test = common::row("test", 1, 0, RowState::Open);
    test.stage = "Test".into();
    let mut build = common::row("build", 1, 0, RowState::Open);
    build.depends_on = vec!["test".into()];
    for row in [&test, &build] {
        let input = serde_json::to_string(row).unwrap();
        service::result(service::invoke(&env, &[], &["add", "release", &input]));
    }
    let blocked = service::invoke(&env, &[], &["stage", "request", "release", "Build"]);
    assert_ne!(blocked.code, 0, "{}", blocked.all());
    assert!(blocked.all().contains("cannot close"), "{}", blocked.all());

    let missing = service::invoke(&env, &[], &["road", "new", "release"]);
    assert_ne!(missing.code, 0, "{}", missing.all());
    let rows = serde_json::to_string(&json!([common::row("fresh", 2, 0, RowState::Open)])).unwrap();
    let started = service::result(service::invoke(
        &env,
        &[],
        &[
            "road", "new", "release", "--reason", "Redraw", "--rows", &rows,
        ],
    ));
    assert_eq!(started["record"]["entry"]["road"]["after_percent"], 0);
    let shown = service::result(service::invoke(&env, &[], &["show", "release"]));
    assert_eq!(shown["road_version"], 2);
    assert_eq!(shown["road_jump"]["reason"], "Redraw");
    service::result(service::invoke(&env, &[], &["road", "undo", "release"]));
    let shown = service::result(service::invoke(&env, &[], &["show", "release"]));
    assert_eq!(shown["road_version"], 1);
}

#[test]
fn a_large_road_with_over_250_rows_replays_cleanly_and_pages_history() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path(), "release").unwrap();
    let padding = "x".repeat(400);
    for n in 0..260 {
        let mut row = common::row(&format!("row{n:03}"), 1, 0, RowState::Open);
        row.title = format!("Row {n:03} {padding}");
        store.change(Change::Add(row), false).unwrap();
    }
    let record = store
        .road_new(
            RoadRequest {
                reason: "Redraw with 260 carried rows".into(),
                rows: None,
            },
            false,
            &human(),
        )
        .unwrap();
    let encoded_len = record.line().unwrap().len();
    assert!(
        encoded_len > 200 * 1024,
        "expected road record over 200 KiB, got {encoded_len}"
    );
    let ledger = store.read().unwrap();
    assert_eq!(ledger.snapshot.road_version, 2);
    assert_eq!(ledger.snapshot.rows.len(), 260);
    store.verify().unwrap();

    // Paging starting at the large RoadNew record must return it as a 1-item page, never empty.
    let (entries, more) = oxidepm_adapter_ledger::paging::page(
        ledger
            .records
            .iter()
            .filter(|r| r.entry.sequence >= record.entry.sequence),
    )
    .unwrap();
    assert_eq!(entries.len(), 1);
    assert!(!more);

    store.road_undo(false, &human()).unwrap();
    let undone = store.read().unwrap();
    assert_eq!(undone.snapshot.road_version, 1);
    store.verify().unwrap();
}

#[test]
fn road_new_rows_verifies_evidence_before_checking_for_new_evidence() {
    use oxidepm_adapter_ledger::evidence::{Evidence, EvidenceKind, EvidenceLink};

    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path(), "release").unwrap();
    let checksum = "a".repeat(64);
    let mut initial = common::row("r1", 1, 1, RowState::Open);
    initial.evidence.push(Evidence::Link(EvidenceLink {
        kind: EvidenceKind::Gate,
        reference: "gate-1".into(),
        checksum: Some(checksum.clone()),
        verification: None,
    }));
    store.change(Change::Add(initial), false).unwrap();

    // Copying the same link without verification (or uppercase checksum) must NOT count as new evidence.
    let mut copied = common::row("r1", 1, 2, RowState::Open);
    copied.evidence.push(Evidence::Link(EvidenceLink {
        kind: EvidenceKind::Gate,
        reference: "gate-1".into(),
        checksum: Some(checksum.to_ascii_uppercase()),
        verification: None,
    }));
    let err = store
        .road_new(
            RoadRequest {
                reason: "Try to advance without new evidence".into(),
                rows: Some(vec![copied]),
            },
            false,
            &human(),
        )
        .unwrap_err();
    assert!(
        err.to_string().contains("new evidence link"),
        "expected new evidence requirement error, got: {err}"
    );
}
