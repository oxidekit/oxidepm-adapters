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

#[test]
fn row_fields_have_an_explicit_public_mapping() {
    let ledger = example();
    let stored = serde_json::to_value(&ledger.snapshot.rows["alpha"]).unwrap();
    let view = serde_json::to_value(public_export(&ledger, NOW)).unwrap();
    let public = &view["rows"][2];

    let unchanged = [
        "id",
        "title",
        "group",
        "stage",
        "state",
        "steps",
        "weight",
        "depends_on",
        "detail_public",
    ];
    let private = ["detail_private", "locked", "updated_by", "feeder"];
    let projected = [
        ("evidence", "evidence"),
        ("stale_after_days", "stale"),
        ("last_moved", "stale"),
        ("updated_at", "stale"),
    ];
    let mut source_fields: Vec<_> = unchanged
        .into_iter()
        .chain(private)
        .chain(projected.map(|(source, _)| source))
        .collect();
    source_fields.sort_unstable();
    assert_eq!(
        source_fields,
        stored.as_object().unwrap().keys().collect::<Vec<_>>()
    );
    let mut public_fields: Vec<_> = unchanged
        .into_iter()
        .chain(projected.map(|(_, target)| target))
        .chain(["live"])
        .collect();
    public_fields.sort_unstable();
    public_fields.dedup();
    assert_eq!(
        public_fields,
        public.as_object().unwrap().keys().collect::<Vec<_>>()
    );
    for field in unchanged {
        assert_eq!(stored[field], public[field], "{field}");
    }
}

#[test]
fn export_matches_the_closed_schema() {
    let schema: Value =
        serde_json::from_str(include_str!("../schemas/ledger-export.schema.json")).unwrap();
    let data = serde_json::to_value(public_export(&example(), NOW)).unwrap();
    check_schema_fields(&schema, &schema, &data);
    let dir = tempfile::tempdir().unwrap();
    let empty = Store::open(dir.path(), "empty").unwrap().read().unwrap();
    let data = serde_json::to_value(public_export(&empty, NOW)).unwrap();
    check_schema_fields(&schema, &schema, &data);
}

// Check the required fields and reject extra properties at every object level.
fn check_schema_fields(root: &Value, schema: &Value, data: &Value) {
    if let Some(reference) = schema["$ref"].as_str() {
        let pointer = reference.strip_prefix('#').unwrap();
        check_schema_fields(root, root.pointer(pointer).unwrap(), data);
        return;
    }
    if let Some(object) = data.as_object() {
        assert_eq!(schema["additionalProperties"], false);
        let required = schema["required"].as_array().unwrap();
        assert_eq!(object.len(), required.len());
        for key in required {
            let key = key.as_str().unwrap();
            check_schema_fields(root, &schema["properties"][key], &object[key]);
        }
    }
    if let Some(items) = data.as_array() {
        for item in items {
            check_schema_fields(root, &schema["items"], item);
        }
    }
}

#[test]
fn formats_match_their_goldens_and_hide_private_values() {
    use oxidepm_adapter_ledger::export::{bar, chat, json, markdown};
    use oxidepm_adapter_ledger::feeders::Live;

    let ledger = example();
    let mut view = public_export(&ledger, NOW);
    view.set_live(&[("beta", Live::fresh(2, 5, NOW))].into());
    let selection = view.select(None, None).unwrap();
    for (output, golden) in [
        (
            json(&view).unwrap(),
            include_str!("golden/export-json.json"),
        ),
        (markdown(&selection), include_str!("golden/export-md.txt")),
        (
            bar(&selection).unwrap(),
            include_str!("golden/export-bar.json"),
        ),
        (
            chat(&selection, false),
            include_str!("golden/export-chat.txt"),
        ),
        (
            chat(&selection, true),
            include_str!("golden/export-chat-emoji.txt"),
        ),
    ] {
        assert!(!output.contains(CANARY));
        assert_eq!(output, golden);
    }
}

#[test]
fn text_formats_escape_controls_and_preserve_character_boundaries() {
    use oxidepm_adapter_ledger::export::{bar, chat, json, markdown};

    let mut ledger = example();
    let row = ledger.snapshot.rows.get_mut("beta").unwrap();
    row.title = format!("line\n\u{1b}[31m\u{85} | <b> {}", "🦀".repeat(5_000));
    row.detail_public = "é".repeat(400);
    row.stage = "Build\tBreak".into();
    let view = public_export(&ledger, NOW);
    let selection = view.select(None, None).unwrap();
    let chat = chat(&selection, false);
    let md = markdown(&selection);
    let bar: Value = serde_json::from_str(&bar(&selection).unwrap()).unwrap();
    for format in [&chat, &md, bar["tooltip"].as_str().unwrap()] {
        assert!(format.contains("line\\n\\u{1b}"));
        assert!(format.contains("\\u{85}"));
        assert!(format.contains(&format!("{}…", "é".repeat(299))));
        assert!(format.contains("🦀…"));
        assert!(!format.contains(&"🦀".repeat(100)));
        assert!(!format.contains('\u{1b}'));
        assert!(!format.contains('\u{85}'));
        assert!(!format.contains('\t'));
    }
    assert!(md.contains(r"\| \<b\>"));
    let output = json(&view).unwrap();
    assert_eq!(output.lines().count(), 1);
    assert!(!output.contains('\u{85}'));
    let data: Value = serde_json::from_str(&output).unwrap();
    let row = &ledger.snapshot.rows["beta"];
    assert_eq!(data["rows"][1]["title"], row.title);
    assert_eq!(data["rows"][1]["detail_public"], row.detail_public);
}

#[test]
fn bar_classes_follow_staleness_and_the_jump_clock() {
    use oxidepm_adapter_ledger::export::bar;

    let mut ledger = example();
    let at = NOW - 3_600_000;
    let class = |ledger: &Ledger, now| {
        let view = public_export(ledger, now);
        let output = bar(&view.select(None, None).unwrap()).unwrap();
        let value: Value = serde_json::from_str(&output).unwrap();
        value["class"].as_str().unwrap().to_owned()
    };
    assert_eq!(class(&ledger, at - 1), "warn");
    assert_eq!(class(&ledger, at), "crit");
    assert_eq!(class(&ledger, at + DAY - 1), "crit");
    assert_eq!(class(&ledger, at + DAY), "warn");

    let road = ledger
        .records
        .iter_mut()
        .find_map(|record| record.entry.road.as_mut())
        .unwrap();
    road.before_percent = 52;
    assert_eq!(class(&ledger, at), "warn");
    let road = ledger
        .records
        .iter_mut()
        .find_map(|record| record.entry.road.as_mut())
        .unwrap();
    road.before_percent = 53;
    assert_eq!(class(&ledger, at), "crit");

    ledger
        .snapshot
        .rows
        .get_mut("alpha")
        .unwrap()
        .stale_after_days = Some(30);
    assert_eq!(class(&ledger, at + DAY), "ok");
    ledger.snapshot.rows.clear();
    assert_eq!(class(&ledger, NOW), "idle");
}

#[test]
fn pages_preserve_stage_order_and_keep_each_row_once() {
    use oxidepm_adapter_ledger::export::json;

    let ledger = rows(500, false);
    let mut after = None;
    let mut ids = Vec::new();
    let mut page_sizes = Vec::new();
    loop {
        let view = public_export(&ledger, NOW);
        let page = view.select(None, after.as_deref()).unwrap().page().unwrap();
        let output = json(&page).unwrap();
        assert!(output.len() <= 192 * 1024);
        assert!(!output.contains(CANARY));
        let data: Value = serde_json::from_str(&output).unwrap();
        let page = data["rows"].as_array().unwrap();
        page_sizes.push(page.len());
        ids.extend(
            page.iter()
                .map(|row| row["id"].as_str().unwrap().to_owned()),
        );
        after = data["next_after"].as_str().map(str::to_owned);
        if after.is_none() {
            break;
        }
    }
    assert_eq!(page_sizes, [100; 5]);
    let mut expected: Vec<_> = ledger.snapshot.rows.values().collect();
    expected.sort_unstable_by_key(|row| (&row.stage, &row.id));
    assert_eq!(
        ids,
        expected
            .iter()
            .map(|row| row.id.as_str())
            .collect::<Vec<_>>()
    );

    let view = public_export(&ledger, NOW);
    assert!(view.select(Some("stage1"), Some("row0000")).is_err());
    let selection = view.select(Some("stage1"), Some("row0001")).unwrap();
    let page = selection.page().unwrap();
    let data = serde_json::to_value(page).unwrap();
    assert_eq!(data["rows"][0]["id"], "row0004");
    assert!(data["rows"]
        .as_array()
        .unwrap()
        .iter()
        .all(|row| row["stage"] == "stage1"));
}

#[test]
fn exports_stay_below_the_frame_limit_and_report_omitted_rows() {
    use oxidepm_adapter_ledger::export::{bar, chat, json, markdown};
    use oxidepm_adapter_proto::limits::Limits;

    let ledger = rows(500, true);
    let view = public_export(&ledger, NOW);
    let selection = view.select(None, None).unwrap();
    for output in [
        markdown(&selection),
        chat(&selection, false),
        chat(&selection, true),
    ] {
        assert!(output.len() <= Limits::PROTOCOL_1.invoke_output_frame);
        assert!(output.ends_with("+440 more rows\n"));
        assert!(!output.contains(CANARY));
    }
    let widget: Value = serde_json::from_str(&bar(&selection).unwrap()).unwrap();
    let tooltip = widget["tooltip"].as_str().unwrap();
    assert!(tooltip.chars().count() <= 1024);
    let shown = tooltip.lines().count() - 2;
    assert!((1..=60).contains(&shown));
    assert!(tooltip.ends_with(&format!("+{} more rows", 500 - shown)));
    assert!(!tooltip.contains(CANARY));

    let mut count = 0;
    let mut cursor = None;
    loop {
        let selection = view.select(None, cursor.as_deref()).unwrap();
        let page = selection.page().unwrap();
        let text = json(&page).unwrap();
        assert!(text.len() <= Limits::PROTOCOL_1.invoke_output_frame);
        assert!(!text.contains(CANARY));
        let data: Value = serde_json::from_str(&text).unwrap();
        let page_size = data["rows"].as_array().unwrap().len();
        assert!((1..100).contains(&page_size));
        count += page_size;
        cursor = data["next_after"].as_str().map(str::to_owned);
        if cursor.is_none() {
            break;
        }
    }
    assert_eq!(count, 500);
}

#[test]
fn deterministic_rows_keep_exports_bounded_and_private() {
    use oxidepm_adapter_ledger::export::{bar, chat, json, markdown};
    use oxidepm_adapter_proto::limits::Limits;

    let mut ledger = rows(1_000, false);
    let mut random = 37u64;
    for row in ledger.snapshot.rows.values_mut() {
        random = random.wrapping_mul(6364136223846793005).wrapping_add(1);
        row.steps = ((random >> 32) % 11) as u8;
        row.state = [RowState::Open, RowState::Running, RowState::Done][(random % 3) as usize];
        row.title = "🐚[]|\r\u{7f}".repeat(((random >> 48) % 200 + 1) as usize);
        row.detail_public = "blue".repeat(((random >> 44) % 300) as usize);
    }

    let view = public_export(&ledger, NOW);
    let selection = view.select(None, None).unwrap();
    for output in [
        bar(&selection).unwrap(),
        chat(&selection, false),
        chat(&selection, true),
        markdown(&selection),
    ] {
        assert!(!output.contains(CANARY));
        assert!(output.len() <= Limits::PROTOCOL_1.invoke_output_frame);
    }
    let mut count = 0;
    let mut cursor = None;
    loop {
        let page = view
            .select(None, cursor.as_deref())
            .unwrap()
            .page()
            .unwrap();
        let output = json(&page).unwrap();
        assert!(!output.contains(CANARY));
        let data: Value = serde_json::from_str(&output).unwrap();
        count += data["rows"].as_array().unwrap().len();
        cursor = data["next_after"].as_str().map(str::to_owned);
        if cursor.is_none() {
            break;
        }
    }
    assert_eq!(count, 1_000);
}

fn rows(count: u32, large: bool) -> Ledger {
    let dir = tempfile::tempdir().unwrap();
    let mut ledger = Store::open(dir.path(), "many").unwrap().read().unwrap();
    for n in 0..count {
        let id = format!("row{n:04}");
        let mut row = common::row(&id, 1, 0, RowState::Open);
        row.stage = format!("stage{}", n % 3);
        row.title = if large {
            "x".repeat(1_200)
        } else {
            "Deliver".into()
        };
        row.detail_public = if large {
            "y".repeat(1_500)
        } else {
            String::new()
        };
        row.detail_private = CANARY.into();
        row.updated_by = CANARY.into();
        row.feeder = Some(CANARY.into());
        row.evidence = vec![
            link(EvidenceKind::Gate, CANARY),
            link(EvidenceKind::Manifest, CANARY),
        ];
        row.validate().unwrap();
        ledger.snapshot.rows.insert(id, row);
    }
    ledger
}
