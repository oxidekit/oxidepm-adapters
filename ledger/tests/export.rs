mod common;

use oxidepm_adapter_ledger::evidence::{Evidence, EvidenceKind, EvidenceLink, Verification};
use oxidepm_adapter_ledger::export::public_export;
use oxidepm_adapter_ledger::journal::hash;
use oxidepm_adapter_ledger::{Change, Entry, Ledger, Operation, Record, Row, RowState, Store};
use oxidepm_adapter_proto::messages::ActorView;
use serde_json::{json, Value};

const DAY: u64 = 86_400_000;
const NOW: u64 = 20 * DAY;
const CANARY: &str = "CANARY-PRIVATE-7f3a";

fn add_row(store: &Store, row: Row) {
    store.change(Change::Add(row), false).unwrap();
}

fn example() -> Ledger {
    use oxidepm_adapter_ledger::roads::RoadRequest;

    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path(), "release").unwrap();
    for n in 0..10 {
        let id = format!("done{n}");
        let mut row = common::row(&id, 1, 10, RowState::Done);
        common::add_gate(&mut row, &id);
        add_row(&store, row);
    }
    for n in 0..4 {
        add_row(
            &store,
            common::row(&format!("open{n}"), 1, 0, RowState::Open),
        );
    }

    let mut alpha = common::row("alpha", 4, 0, RowState::Open);
    alpha.stage = "Verify".into();
    alpha.title = "Check the release".into();
    let mut beta = common::row("beta", 4, 0, RowState::Open);
    beta.title = "Publish the packages".into();
    beta.depends_on = vec!["alpha".into()];
    let mut gamma = common::row("gamma", 5, 0, RowState::Open);
    gamma.title = "Update the release notes".into();
    let road = store
        .road_new(
            RoadRequest {
                reason: "The scope was redrawn".into(),
                rows: Some(vec![alpha, beta, gamma]),
            },
            false,
            &ActorView {
                class: "human".into(),
                label: CANARY.into(),
            },
        )
        .unwrap();
    let jump = road.entry.road.as_ref().unwrap();
    assert_eq!((jump.before_percent, jump.after_percent), (71, 43));

    // Give the journal a fixed clock so the export is reproducible.
    let ledger = store.read().unwrap();
    let mut records: Vec<_> = ledger
        .records
        .into_iter()
        .map(|record| record.entry)
        .collect();
    let redraw = records.last_mut().unwrap();
    redraw.moved_at = Some(NOW - 3_600_000);
    let rows = &mut redraw.road.as_mut().unwrap().rows;
    rows[0].last_moved = Some(NOW - 8 * DAY);
    rows[0].stale_after_days = Some(7);
    let mut gamma = rows[2].clone();
    gamma.state = RowState::Done;
    gamma.steps = 10;
    gamma.weight = 1;
    let mut beta = rows[1].clone();
    beta.state = RowState::Running;
    beta.steps = 3;
    beta.weight = 10;
    beta.locked = true;
    beta.detail_public = "Packages for both architectures".into();
    beta.detail_private = CANARY.into();
    beta.updated_by = CANARY.into();
    beta.feeder = Some(CANARY.into());
    beta.evidence = vec![
        link(EvidenceKind::Commit, "refs:release-1.0"),
        link(EvidenceKind::Gate, &format!("/gate/{CANARY}")),
        link(EvidenceKind::Decision, "12"),
        link(EvidenceKind::Manifest, &format!("/manifest/{CANARY}")),
        link(EvidenceKind::Commit, "/private/repo"),
        Evidence::Legacy(CANARY.into()),
    ];
    for (before, after) in [(rows[1].clone(), beta), (rows[2].clone(), gamma)] {
        records.push(Entry {
            sequence: records.len() as u64 + 1,
            previous_sha256: None,
            operation: Operation::Set,
            row_id: after.id.clone(),
            before: Some(before),
            after: Some(after),
            moved_at: Some(NOW - DAY),
            evidence: None,
            stage_sign_off: None,
            road: None,
        });
    }
    let mut previous = None;
    let mut bytes = Vec::new();
    for mut entry in records {
        entry.previous_sha256 = previous;
        let line = Record::new(entry).unwrap().line().unwrap();
        previous = Some(hash(&line));
        bytes.extend(line);
    }
    let ledger_dir = dir.path().join("ledgers/release");
    std::fs::write(ledger_dir.join("history.jsonl"), bytes).unwrap();
    std::fs::remove_file(ledger_dir.join("current.json")).unwrap();
    store.read().unwrap()
}

fn link(kind: EvidenceKind, reference: &str) -> Evidence {
    Evidence::Link(EvidenceLink {
        kind,
        reference: reference.into(),
        checksum: Some("a".repeat(64)),
        verification: Some(Verification::Verified),
    })
}

#[test]
fn projects_only_public_fields() {
    let view = serde_json::to_value(public_export(&example(), NOW)).unwrap();
    assert_eq!(view["schema_version"], 1);
    assert_eq!(view["name"], "release");
    assert_eq!(view["generated_at"], NOW);
    assert_eq!(view["road_version"], 2);
    assert_eq!(view["percent"], 56);
    assert_eq!(view["finished_rows"], 10);
    assert_eq!(
        view["road_jump"],
        json!({"before_percent": 71, "after_percent": 43, "reason": "The scope was redrawn", "at": NOW - 3_600_000})
    );
    assert_eq!(view["rows"][0]["id"], "beta");
    assert_eq!(view["rows"][0]["depends_on"], json!(["alpha"]));
    assert_eq!(view["rows"][0]["live"], Value::Null);
    assert_eq!(
        view["rows"][0]["evidence"],
        json!([
            {"kind": "commit", "ref": "refs:release-1.0"},
            {"kind": "gate", "ref": null},
            {"kind": "decision", "ref": "12"},
            {"kind": "manifest", "ref": null},
            {"kind": "commit", "ref": null},
        ])
    );
    assert_eq!(view["rows"][1]["id"], "gamma");
    assert_eq!(
        view["rows"][2]["stale"],
        json!({"since_days": 8, "after_days": 7})
    );
    assert!(!view.to_string().contains(CANARY));
}
