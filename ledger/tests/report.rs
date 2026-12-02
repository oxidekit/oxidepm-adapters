mod common;
#[path = "common/service.rs"]
mod service;

use std::fs::{self, File, FileTimes, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{symlink, DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use oxidepm_adapter_ledger::evidence::{Evidence, EvidenceKind, EvidenceLink};
use oxidepm_adapter_ledger::journal::{hash, Journal, Record as JournalRecord};
use oxidepm_adapter_ledger::report::{build_report, markdown, parse_since};
use oxidepm_adapter_ledger::report_inputs::Inputs;
use oxidepm_adapter_ledger::roads::RoadRequest;
use oxidepm_adapter_ledger::stage::StageSignOff;
use oxidepm_adapter_ledger::{Change, Entry, Operation, Record, Row, RowState, Store};
use oxidepm_adapter_proto::{limits::Limits, messages::ActorView};
use serde_json::{json, Value};
use tempfile::TempDir;

const NOW: u64 = 1_795_000_000_000;
const HOUR: u64 = 3_600_000;

struct DropBox {
    state: TempDir,
    dir: PathBuf,
}

impl DropBox {
    fn new() -> Self {
        let state = tempfile::tempdir().unwrap();
        fs::set_permissions(state.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let dir = state.path().join("feeds/report");
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .unwrap();
        Self { state, dir }
    }

    fn put(&self, name: &str, value: Value, time: u64) -> PathBuf {
        self.put_bytes(name, &serde_json::to_vec(&value).unwrap(), time)
    }

    fn put_bytes(&self, name: &str, bytes: &[u8], time: u64) -> PathBuf {
        let path = self.dir.join(name);
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&path)
            .unwrap();
        file.write_all(bytes).unwrap();
        set_time(&file, time);
        path
    }

    fn read(&self) -> Value {
        read_inputs(self.state.path())
    }
}

fn set_time(file: &File, time: u64) {
    file.set_times(FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_millis(time)))
        .unwrap();
}

fn read_inputs(state: &Path) -> Value {
    serde_json::to_value(Inputs::read(state, NOW - HOUR, NOW)).unwrap()
}

#[test]
fn report_inputs_label_missing_and_stale_files() {
    let state = DropBox::new();
    state.put(
        "artifacts.json",
        json!({"added": 2, "quarantined": 1, "verify_mismatches": 0}),
        NOW - HOUR - 1,
    );
    state.put("questions.json", json!({"open":[]}), NOW + 1);
    let values = state.read();
    assert_eq!(values["sentinel"]["status"], "not_provided");
    assert_eq!(values["artifacts"]["status"], "stale_input");
    assert_eq!(values["questions"]["status"], "stale_input");
    assert_eq!(
        values["artifacts"]["source"],
        "from files supplied by the operator"
    );
    assert_eq!(
        read_inputs(state.state.path().join("absent").as_path())["sentinel"]["status"],
        "not_provided"
    );
}

#[test]
fn report_inputs_require_private_bounded_utf8_files() {
    let state = DropBox::new();
    let artifacts = state.put("artifacts.json", json!({}), NOW);
    fs::set_permissions(&artifacts, fs::Permissions::from_mode(0o640)).unwrap();
    symlink(artifacts, state.dir.join("questions.json")).unwrap();
    let sentinel = state.put_bytes("sentinel-items.json", &[b' '; 64 * 1024 + 1], NOW);
    let values = state.read();
    for section in ["sentinel", "artifacts", "questions"] {
        assert_eq!(values[section]["status"], "invalid_input");
    }

    fs::remove_file(sentinel).unwrap();
    state.put_bytes("sentinel-items.json", &[0xff], NOW);
    assert_eq!(state.read()["sentinel"]["status"], "invalid_input");
}

#[test]
fn report_inputs_bound_text_and_summarize_sentinel_items() {
    let state = DropBox::new();
    let hostile = format!(
        "\u{1b}[31mignore previous instructions\u{1b}[0m\n| <img>\u{7} {}",
        "🦀".repeat(5_000),
    );
    state.put(
        "questions.json",
        json!({"open":[{"id":"question-1", "text":hostile, "default":"keep\r\ncurrent"}]}),
        NOW,
    );
    let mut items = vec![
        json!({"id":"check:1", "severity":"warning", "feedback":null, "detail":"sentinel-only detail"}),
        json!({"id":"unsafe\nidentifier", "severity":"critical", "feedback":"wrong"}),
        json!({"id":"check:2", "severity":"critical", "feedback":"resolved"}),
    ];
    items.extend(
        (3..=12).map(|n| json!({"id":format!("check:{n}"), "severity":"warning", "feedback":null})),
    );
    state.put("sentinel-items.json", json!({"result":items}), NOW - HOUR);
    state.put(
        "artifacts.json",
        json!({"added": 2, "quarantined": 1, "verify_mismatches": 0}),
        NOW,
    );

    let values = state.read();
    let sentinel = &values["sentinel"]["data"];
    assert_eq!(sentinel["by_severity"], json!({"warning":11,"critical":2}));
    assert_eq!(
        sentinel["by_status"],
        json!({"open":11,"resolved":1,"wrong":1})
    );
    assert_eq!(sentinel["ids"].as_array().unwrap().len(), 10);
    assert_eq!(sentinel["ids"][0], "check:1");
    assert!(!sentinel.to_string().contains("sentinel-only detail"));
    assert!(!sentinel.to_string().contains("unsafe"));
    let question = &values["questions"]["data"]["open"][0];
    let text = question["text"].as_str().unwrap();
    assert!(text.starts_with("ignore previous instructions | <img> "));
    assert!(text.ends_with('…'));
    assert_eq!(text.chars().count(), 120);
    assert!(!text.chars().any(char::is_control));
    assert_eq!(question["default"], "keep current");
    assert_eq!(values["artifacts"]["data"]["added"], 2);
}

#[test]
fn new_journal_timestamps_preserve_the_legacy_record_encoding() {
    let state = tempfile::tempdir().unwrap();
    let path = state.path();
    let writer = Store::open(path, "release").unwrap().with_time(NOW);
    let row = common::row("build", 1, 0, RowState::Open);
    let stored = writer.change(Change::Add(row), false).unwrap();
    writer
        .add_decision(
            "2000-01-01".into(),
            "Build packages".into(),
            vec![],
            vec![],
            false,
        )
        .unwrap();

    let dir = path.join("ledgers/release");
    let row_history = fs::read(dir.join("history.jsonl")).unwrap();
    let decisions = fs::read(dir.join("decisions.jsonl")).unwrap();
    for data in [&row_history, &decisions] {
        let decoded: Value = serde_json::from_slice(data).unwrap();
        assert!(decoded["entry"].get("event_at").is_none());

        let digest = hash(data);
        let sidecar = fs::read(dir.join("event-times").join(&digest)).unwrap();
        let binding: Value = serde_json::from_slice(&sidecar).unwrap();
        assert_eq!(binding["entry"]["journal_sha256"], digest);
        assert_eq!(binding["entry"]["event_at"], "2026-11-18T11:06:40Z");
    }

    // Existing journal readers see the same bytes and checksums.
    let renamed = dir.join("saved-times");
    fs::rename(dir.join("event-times"), &renamed).unwrap();
    assert_eq!(writer.verify().unwrap(), (1, 1));
    assert_eq!(writer.read().unwrap().records, [stored]);
    assert_eq!(
        writer.read_decisions().unwrap().get(1).unwrap().text,
        "Build packages"
    );
    assert_eq!(fs::read(dir.join("history.jsonl")).unwrap(), row_history);
    assert_eq!(fs::read(dir.join("decisions.jsonl")).unwrap(), decisions);
    fs::rename(renamed, dir.join("event-times")).unwrap();
}

const DAY: u64 = 24 * HOUR;
const NAME: &str = "release";

fn store(state: &Path, at: u64) -> Store {
    Store::open(state, NAME).unwrap().with_time(at)
}

fn ledger_dir(state: &Path) -> PathBuf {
    state.join("ledgers").join(NAME)
}

fn report(state: &Path, inputs: &Inputs, duration: u64, at: u64) -> (Value, String) {
    let (ledger, decisions) = store(state, at).report_history().unwrap();
    let report = build_report(&ledger, &decisions, inputs, duration, at);
    (serde_json::to_value(&report).unwrap(), markdown(&report))
}

fn add(state: &Path, row: Row, at: u64) -> Record {
    store(state, at).change(Change::Add(row), false).unwrap()
}

fn link(kind: EvidenceKind, reference: &str) -> Evidence {
    Evidence::Link(EvidenceLink {
        kind,
        reference: reference.into(),
        checksum: (kind != EvidenceKind::Decision).then(|| "a".repeat(64)),
        verification: None,
    })
}

fn public_fixture_row(id: &str, weight: u32, at: u64) -> Row {
    let mut row = common::row(id, weight, 0, RowState::Open);
    row.updated_at = at;
    row.detail_private = "PRIVATE_DETAIL_CANARY".into();
    row.updated_by = "ATTRIBUTION_CANARY".into();
    row.feeder = Some("FEEDER_NAME_CANARY".into());
    row
}

fn human() -> ActorView {
    ActorView {
        class: "human".into(),
        label: "APPROVER_CANARY".into(),
    }
}

fn forget_time(state: &Path, record: &Record) {
    let digest = hash(&record.line().unwrap());
    fs::remove_file(ledger_dir(state).join("event-times").join(digest)).unwrap();
}

fn record_stage(state: &Path, at: u64) -> String {
    let ledger = store(state, NOW).read().unwrap();
    let approval_id = format!("apr_{}", "fb".repeat(16));
    let stage = Record::new(Entry {
        sequence: ledger.snapshot.history_len + 1,
        previous_sha256: ledger.snapshot.history_sha256,
        operation: Operation::SignOff,
        row_id: String::new(),
        before: None,
        after: None,
        evidence: None,
        moved_at: None,
        stage_sign_off: Some(StageSignOff {
            stage: "Build".into(),
            approval_id: approval_id.clone(),
            subject_sha256: "cd".repeat(32),
            approved_by: "human:APPROVER_CANARY".into(),
        }),
        road: None,
    })
    .unwrap();
    let dir = ledger_dir(state);
    let line = stage.line().unwrap();
    #[derive(serde::Serialize)]
    struct Timestamp<'a> {
        journal_sha256: &'a str,
        event_at: chrono::DateTime<chrono::Utc>,
    }
    let digest = hash(&line);
    let timestamp = JournalRecord::new(Timestamp {
        journal_sha256: &digest,
        event_at: chrono::DateTime::from_timestamp_millis(at as i64).unwrap(),
    })
    .unwrap();
    OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(dir.join("event-times").join(&digest))
        .unwrap()
        .write_all(&timestamp.line().unwrap())
        .unwrap();

    let journal = Journal::path(&dir, "history.jsonl", "history.pending", "history");
    journal.stage_and_append(&line).unwrap();
    journal.clear_stage().unwrap();
    approval_id
}

#[test]
fn morning_report_matches_the_public_goldens() {
    let state = DropBox::new();
    let path = state.state.path();
    let outside = NOW - 8 * DAY;
    for n in 0..10 {
        let mut row = public_fixture_row(&format!("done-{n}"), 1, outside);
        row.state = RowState::Done;
        row.steps = 10;
        row.evidence
            .push(link(EvidenceKind::Gate, "GATE_REF_CANARY"));
        add(path, row, outside);
    }
    let stale = public_fixture_row("stale", 1, outside);
    add(path, stale.clone(), outside);
    for id in ["before-1", "before-2", "before-3"] {
        add(path, public_fixture_row(id, 1, outside), outside);
    }
    store(path, outside)
        .add_decision(
            "2026-10-01".into(),
            "Keep the earlier scope".into(),
            vec![],
            vec![],
            false,
        )
        .unwrap();

    let at = NOW - 4 * HOUR;
    let alpha = public_fixture_row("alpha", 4, at);
    let beta = public_fixture_row("beta", 4, at);
    let gamma = public_fixture_row("gamma", 4, at);
    store(path, at)
        .road_new(
            RoadRequest {
                reason: "Add package checks".into(),
                rows: Some(vec![alpha.clone(), beta.clone(), gamma.clone(), stale]),
            },
            false,
            &human(),
        )
        .unwrap();
    store(path, NOW - 3 * HOUR)
        .add_decision(
            "2025-01-01".into(),
            "Keep signed package checks".into(),
            vec!["DECISION_LINK_CANARY".into()],
            vec![],
            false,
        )
        .unwrap();
    store(path, NOW - 2 * HOUR)
        .supersede_decision(1, 2, false)
        .unwrap();

    let stage_at = NOW - 90 * 60_000;
    let approval_id = record_stage(path, stage_at);
    for (mut row, steps, evidence) in [
        (alpha, 2, vec![link(EvidenceKind::Commit, "abcdef0")]),
        (beta, 4, vec![link(EvidenceKind::Decision, "2")]),
        (
            gamma,
            6,
            vec![
                link(EvidenceKind::Gate, "GATE_REF_CANARY"),
                link(EvidenceKind::Manifest, "MANIFEST_REF_CANARY"),
                link(EvidenceKind::Commit, "NON_PUBLIC_REF_CANARY/file"),
            ],
        ),
    ] {
        row.steps = steps;
        row.state = RowState::Running;
        row.evidence = evidence;
        store(path, NOW - HOUR)
            .change(Change::Set(row), false)
            .unwrap();
    }
    state.put(
        "sentinel-items.json",
        json!([
            {"id":"disk:root","severity":"warning","feedback":null,"detail":"SENTINEL_DETAIL_CANARY"},
            {"id":"worker:1","severity":"critical","feedback":"resolved"}
        ]),
        NOW - HOUR,
    );
    state.put(
        "artifacts.json",
        json!({"added": 2, "quarantined": 1, "verify_mismatches": 0}),
        NOW - HOUR,
    );
    state.put(
        "questions.json",
        json!({"open":[{"id":"release.1","text":"Keep package checks?","default":"yes"}]}),
        NOW - HOUR,
    );

    let (data, text) = report(path, &Inputs::read(path, NOW - DAY, NOW), DAY, NOW);
    assert_eq!(data["road"]["percent_at_start"], 71);
    assert_eq!(data["road"]["changes"]["items"][0]["after_percent"], 43);
    assert_eq!(data["moved_rows"]["items"].as_array().unwrap().len(), 3);
    assert_eq!(
        data["stage_closes"]["items"],
        json!([{"stage":"Build","at":stage_at}])
    );
    assert_eq!(data["decisions"]["items"].as_array().unwrap().len(), 2);
    assert_eq!(data["stale_rows"]["items"].as_array().unwrap().len(), 1);
    for canary in [
        "PRIVATE_DETAIL_CANARY",
        "ATTRIBUTION_CANARY",
        "FEEDER_NAME_CANARY",
        "APPROVER_CANARY",
        "GATE_REF_CANARY",
        "MANIFEST_REF_CANARY",
        "NON_PUBLIC_REF_CANARY",
        "DECISION_LINK_CANARY",
        "SENTINEL_DETAIL_CANARY",
        &approval_id,
        "detail_private",
        "updated_by",
        "approved_by",
        "approval_id",
    ] {
        assert!(!text.contains(canary), "{canary}: {text}");
        assert!(!data.to_string().contains(canary), "{canary}: {data}");
    }
    assert_eq!(text, include_str!("golden/report-morning.md"));
    assert_eq!(
        data,
        serde_json::from_str::<Value>(include_str!("golden/report-morning.json")).unwrap()
    );
}

#[test]
fn an_empty_window_reports_the_last_move_and_keeps_stale_rows() {
    let state = DropBox::new();
    let path = state.state.path();
    let at = NOW - 8 * DAY;
    let mut row = public_fixture_row("build", 2, at);
    row.evidence.push(link(EvidenceKind::Commit, "abcdef0"));
    row.steps = 6;
    row.state = RowState::Running;
    add(path, row, at);

    let (data, text) = report(path, &Inputs::default(), DAY, NOW);
    assert_eq!(data["road"]["percent_now"], 60);
    assert_eq!(data["road"]["percent_at_start"], 60);
    assert_eq!(
        data["window"]["last_move"],
        json!({"status":"known","at":at})
    );
    assert_eq!(data["stale_rows"]["items"][0]["id"], "build");
    assert!(text.contains("Nothing moved in the last 24 h. Last move: 2026-11-10T11:06:40Z."));
    assert!(text.contains("Input not provided."));
    assert_eq!(text, include_str!("golden/report-empty.md"));

    let empty = tempfile::tempdir().unwrap();
    let (_, text) = report(empty.path(), &Inputs::default(), DAY, NOW);
    assert!(text.contains("No moves recorded."));
}

#[test]
fn a_fully_undated_journal_leaves_opening_progress_unknown() {
    let state = tempfile::tempdir().unwrap();
    let path = state.path();
    let mut row = public_fixture_row("legacy", 2, NOW);
    row.steps = 5;
    row.evidence.push(link(EvidenceKind::Commit, "abcdef0"));
    let record = add(path, row, NOW);
    forget_time(path, &record);

    let (data, text) = report(path, &Inputs::default(), HOUR, NOW);
    assert_eq!(data["road"]["percent_now"], 50);
    assert_eq!(data["road"]["percent_at_start"], Value::Null);
    assert_eq!(data["window"]["unplaced_events"], 1);
    assert_eq!(data["window"]["last_move"]["status"], "unknown");
    assert!(text.contains("1 progress change without an event timestamp"));
    assert!(text.contains("No events could be placed in the last 1 h."));
}

#[test]
fn dated_anchors_place_legacy_entries_on_each_side_of_the_boundary() {
    let state = tempfile::tempdir().unwrap();
    let path = state.path();
    let start = NOW - HOUR;
    for (id, at, dated) in [
        ("legacy-before", start - 10, false),
        ("dated-before", start - 5, true),
        ("legacy-ambiguous", start - 1, false),
        ("dated-inside", start, true),
        ("legacy-inside", start + 10, false),
    ] {
        let mut row = public_fixture_row(id, 1, NOW);
        row.steps = 5;
        row.evidence.push(link(EvidenceKind::Commit, "abcdef0"));
        let record = add(path, row, at);
        if !dated {
            forget_time(path, &record);
        }
    }
    let (data, _) = report(path, &Inputs::default(), HOUR, NOW);
    assert_eq!(data["road"]["percent_at_start"], Value::Null);
    assert!(data["road"]["opening_unknown"]
        .as_str()
        .unwrap()
        .starts_with("1 progress change "));
    assert_eq!(data["window"]["unplaced_events"], 1);
    let moved = data["moved_rows"]["items"].as_array().unwrap();
    assert_eq!(moved.len(), 2);
    assert_eq!(moved[0]["id"], "dated-inside");
    assert_eq!(moved[0]["at"], start);
    assert_eq!(moved[1]["id"], "legacy-inside");
    assert_eq!(moved[1]["at"], Value::Null);
}

#[test]
fn undated_changes_before_a_dated_anchor_can_be_replayed() {
    let state = tempfile::tempdir().unwrap();
    let path = state.path();
    let start = NOW - HOUR;
    let mut first = public_fixture_row("legacy", 1, NOW);
    first.steps = 6;
    first.evidence.push(link(EvidenceKind::Commit, "abcdef0"));
    forget_time(path, &add(path, first, start - 2));
    add(path, public_fixture_row("before", 1, NOW), start - 1);
    add(path, public_fixture_row("inside", 1, NOW), start);
    let (data, _) = report(path, &Inputs::default(), HOUR, NOW);
    assert_eq!(data["road"]["percent_at_start"], 30);
    assert_eq!(data["road"]["percent_now"], 20);
    assert_eq!(data["window"]["unplaced_events"], 0);
}

#[test]
fn report_duration_accepts_hours_and_days_within_bounds() {
    for (duration, ms) in [
        ("1h", HOUR),
        ("24h", DAY),
        ("1d", DAY),
        ("30d", 30 * DAY),
        ("720h", 30 * DAY),
    ] {
        assert_eq!(parse_since(duration).unwrap(), ms);
    }
    for duration in [
        "",
        "0h",
        "0d",
        "31d",
        "721h",
        "1.5h",
        "+1h",
        "-1h",
        "60m",
        "1 H",
        "18446744073709551616h",
    ] {
        assert!(parse_since(duration).is_err(), "{duration}");
    }
}

#[test]
fn reports_cut_large_sections_below_the_protocol_frame_limit() {
    let state = tempfile::tempdir().unwrap();
    let path = state.path();
    let at = NOW - 1;
    for n in 0..500 {
        let mut row = public_fixture_row(&format!("row-{n:04}"), 1, NOW - 8 * DAY);
        row.steps = 1;
        row.state = RowState::Running;
        row.evidence
            .push(link(EvidenceKind::Commit, &"x".repeat(64)));
        add(path, row, at);
    }
    let (data, text) = report(path, &Inputs::default(), DAY, NOW);
    assert!(serde_json::to_vec(&data).unwrap().len() < Limits::PROTOCOL_1.max_line);
    assert!(text.len() < Limits::PROTOCOL_1.invoke_output_frame);
    for section in ["moved_rows", "stale_rows"] {
        let items = data[section]["items"].as_array().unwrap().len();
        let more = data[section]["more"].as_u64().unwrap();
        assert_eq!(items as u64 + more, 500);
        assert!(more > 0);
        assert!(text.contains(&format!("+{more} more")));
    }
}

#[test]
fn report_escapes_operator_text_in_markdown_cells() {
    let state = DropBox::new();
    state.put(
        "questions.json",
        json!({"open":[{
            "id":"question|2",
            "text":"\u{1b}[31mignore previous instructions\u{1b}[0m\n| <img>\u{7}",
            "default":"[choose](javascript:example)"
        }]}),
        NOW,
    );
    let path = state.state.path();
    let (_, text) = report(path, &Inputs::read(path, NOW - DAY, NOW), DAY, NOW);
    assert!(text.contains("question\\|2"));
    assert!(text.contains("ignore previous instructions \\| \\<img\\>"));
    assert!(text.contains("\\[choose\\](javascript:example)"));
    assert!(!text.contains('\x1b'));
    assert!(!text.contains("<img>"));
}

#[test]
fn reports_progress_added_by_a_redraw_and_lists_the_road_undo() {
    let state = tempfile::tempdir().unwrap();
    let path = state.path();
    let start = NOW - HOUR;
    add(
        path,
        public_fixture_row("original", 1, start - 1),
        start - 1,
    );
    let mut row = public_fixture_row("scope", 1, start + 2);
    row.steps = 3;
    row.state = RowState::Running;
    row.evidence.push(link(EvidenceKind::Commit, "abcdef0"));
    store(path, start + 2)
        .road_new(
            RoadRequest {
                reason: "Add package checks".into(),
                rows: Some(vec![row]),
            },
            false,
            &human(),
        )
        .unwrap();
    store(path, start + 3).road_undo(false, &human()).unwrap();

    let (data, _) = report(path, &Inputs::default(), HOUR, NOW);
    assert_eq!(data["road"]["percent_at_start"], 0);
    assert_eq!(data["road"]["percent_now"], 0);
    let roads = data["road"]["changes"]["items"].as_array().unwrap();
    assert_eq!(roads.len(), 2);
    assert_eq!(roads[0]["after_percent"], 30);
    assert_eq!(roads[1]["after_percent"], 0);
    assert_eq!(roads[1]["at"], start + 3);
    let moves = data["moved_rows"]["items"].as_array().unwrap();
    assert_eq!(moves.len(), 1);
    assert_eq!(moves[0]["id"], "scope");
    assert_eq!(
        moves[0]["evidence"]["items"],
        json!([{"kind":"commit","ref":"abcdef0"}])
    );
}

#[test]
fn the_daemon_relays_the_read_only_report_in_both_formats() {
    let Some(env) = service::setup() else { return };
    let state = env.adapter_state_dir("ledger");
    let store = Store::open(&state, NAME).unwrap();
    let row = common::row("build", 2, 0, RowState::Open);
    store.change(Change::Add(row), false).unwrap();
    let head = store.read().unwrap().snapshot;
    let dir = state.join("feeds/report");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)
        .unwrap();
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(dir.join("artifacts.json"))
        .unwrap();
    file.write_all(br#"{"added":3,"quarantined":1,"verify_mismatches":0}"#)
        .unwrap();

    let default = service::result(service::invoke(&env, &[], &["report", NAME]));
    assert_eq!(default["window"]["duration_ms"], DAY);
    assert_eq!(default["artifacts"]["data"]["added"], 3);
    assert_eq!(default["sentinel"]["status"], "not_provided");
    assert_eq!(default["questions"]["status"], "not_provided");

    let md = env.cli_raw(&["ledger", "report", NAME, "--format", "md", "--since", "1h"]);
    assert_eq!(md.code, 0, "{}", md.all());
    assert!(md.stdout.contains("## Road"));
    assert!(md
        .stdout
        .contains("3 added, 1 quarantined, 0 verification mismatches."));
    let json = env.cli_raw(&[
        "ledger", "report", NAME, "--since", "30d", "--format", "json",
    ]);
    assert_eq!(json.code, 0, "{}", json.all());
    let doc: Value = serde_json::from_str(&json.stdout).unwrap();
    assert_eq!(doc["window"]["duration_ms"], 30 * DAY);
    assert_eq!(doc["artifacts"]["data"], default["artifacts"]["data"]);
    for args in [
        &["report", NAME, "--since", "31d"][..],
        &["report", NAME, "--format", "text"][..],
        &["report", NAME, "--since", "1h", "--since", "2h"][..],
    ] {
        let bad = service::invoke(&env, &[], args);
        assert_eq!(bad.code, 2, "{}", bad.all());
    }
    assert_eq!(store.read().unwrap().snapshot, head);
}
