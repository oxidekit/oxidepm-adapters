use std::path::Path;
use std::process::Command;

use oxidepm_adapter_explainer::advisor::{EvidenceId, KnowledgeBase, Suggestion, BUNDLED_ADAPTERS};
use serde_json::{json, Value};

#[test]
fn compiled_rules_match_the_advice_contract() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let schema: Value =
        serde_json::from_slice(&std::fs::read(root.join("schemas/advice.schema.json")).unwrap())
            .unwrap();
    let rules = serde_json::to_value(KnowledgeBase::compiled().unwrap()).unwrap();
    let contract = &schema["properties"]["rules"]["items"];
    assert_eq!(schema["properties"]["rules"]["minItems"], 1);
    assert_eq!(schema["properties"]["rules"]["maxItems"], 32);
    assert_eq!(contract["additionalProperties"], false);
    assert_eq!(
        contract["required"],
        json!([
            "id",
            "pattern",
            "threshold",
            "window_days",
            "adapter",
            "why"
        ])
    );
    assert_eq!(contract["properties"]["id"]["maxLength"], 64);
    assert_eq!(
        contract["properties"]["pattern"]["enum"],
        json!([
            "manual_restart",
            "crash_loop_repeat",
            "unhealthy_repeat",
            "disk_floor_repeat"
        ])
    );
    assert_eq!(contract["properties"]["threshold"]["minimum"], 1);
    assert_eq!(contract["properties"]["threshold"]["maximum"], 1000);
    assert_eq!(contract["properties"]["window_days"]["minimum"], 1);
    assert_eq!(contract["properties"]["window_days"]["maximum"], 90);
    assert_eq!(contract["properties"]["why"]["minLength"], 1);
    assert_eq!(contract["properties"]["why"]["maxLength"], 120);
    assert_eq!(
        contract["properties"]["adapter"]["enum"],
        json!(BUNDLED_ADAPTERS)
    );
    assert_eq!(
        contract["properties"]["docs"]["enum"],
        json!(["adapters/notifier", "adapters/exporter-prometheus"])
    );
    let expected = [
        ("manual_restart", 10, 3, "watch"),
        ("crash_loop_repeat", 3, 7, "notifier"),
        ("unhealthy_repeat", 5, 7, "exporter-prometheus"),
    ];
    for (rule, (pattern, threshold, window, adapter)) in
        rules["rules"].as_array().unwrap().iter().zip(expected)
    {
        let rule_keys = rule.as_object().unwrap();
        let properties = contract["properties"].as_object().unwrap();
        assert!(rule_keys.keys().all(|key| properties.contains_key(key)));
        assert!(contract["required"]
            .as_array()
            .unwrap()
            .iter()
            .all(|key| { rule_keys.contains_key(key.as_str().unwrap()) }));
        assert_eq!(rule["pattern"], pattern);
        assert_eq!(rule["threshold"], threshold);
        assert_eq!(rule["window_days"], window);
        assert_eq!(rule["adapter"], adapter);
    }
    assert_eq!(rules["rules"].as_array().unwrap().len(), expected.len());
}

#[test]
fn knowledge_base_refuses_invalid_rules() {
    let rule = r#"
[[rules]]
id = "restart"
pattern = "manual_restart"
threshold = 10
window_days = 3
adapter = "watch"
why = "Watch for file changes."
"#;
    assert!(KnowledgeBase::parse(rule).is_ok());
    for (from, to) in [
        ("id = \"restart\"", "id = \"restart guide\""),
        ("manual_restart", "any_command"),
        ("= 10", "= 0"),
        ("= 10", "= 1001"),
        ("= 3", "= 0"),
        ("= 3", "= 91"),
        ("\"watch\"", "\"sentinel\""),
        ("Watch for file changes.", ""),
        ("Watch for file changes.", "Line one\\nLine two"),
        ("Watch for file changes.", "Line one\u{2028}Line two"),
    ] {
        assert!(
            KnowledgeBase::parse(&rule.replace(from, to)).is_err(),
            "{from} -> {to}"
        );
    }
    assert!(
        KnowledgeBase::parse(&rule.replace("Watch for file changes.", &"a".repeat(121))).is_err()
    );
    let other = rule.replace("Watch for file changes.", "Restart when files change.");
    assert!(KnowledgeBase::parse(&format!("{rule}{other}")).is_err());
    assert!(KnowledgeBase::parse(&format!("{rule}docs = \"adapters/watch\"\n")).is_err());
    assert!(KnowledgeBase::parse(&format!("{rule}extra = true\n")).is_err());
}

#[test]
fn allowed_adapters_match_the_bundle_script() {
    let script =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../oxidepm/scripts/build-adapter-bundle.sh");
    if !script.is_file() {
        eprintln!("The sibling bundle script is unavailable.");
        return;
    }
    let output = Command::new("bash")
        .arg(script)
        .arg("--list")
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .collect::<Vec<_>>(),
        BUNDLED_ADAPTERS
    );
}

#[test]
fn suggestion_requires_count_and_valid_evidence() {
    let kb = KnowledgeBase::compiled().unwrap();
    let rule = &kb.rules()[0];
    let evidence = EvidenceId::parse("audit:42").unwrap();
    assert!(EvidenceId::parse("").is_none());
    assert!(EvidenceId::parse("audit:42\n").is_none());
    assert!(EvidenceId::parse(&"a".repeat(65)).is_none());
    assert!(Suggestion::try_new(rule, 9, vec![evidence.clone()]).is_none());
    assert!(Suggestion::try_new(rule, 10, vec![]).is_none());
    let data =
        serde_json::to_value(Suggestion::try_new(rule, 10, vec![evidence]).unwrap()).unwrap();
    assert_eq!(data["threshold"], 10);
    assert_eq!(data["evidence_total"], 1);
    assert_eq!(data["evidence_ids"], json!(["audit:42"]));
}
fn audit_row(seq: u64, at: &str, names: &[&str]) -> Value {
    let mut row: Value =
        serde_json::from_str(include_str!("fixtures/advisor/audit-row.json")).unwrap();
    row["seq"] = json!(seq);
    row["ts"] = json!(at);
    row["targets"] = names
        .iter()
        .map(|name| json!({"id": 7, "name": name}))
        .collect();
    row
}

const NOW: u64 = 1_767_744_000_000; // 2026-01-07T00:00:00Z
const INSIDE: &str = "2026-01-06T12:00:00.123Z";
const LOWER_EDGE: &str = "2026-01-04T00:00:00Z";

#[test]
fn audit_counts_distinct_allowed_requests_per_app_in_both_formats() {
    let kb = KnowledgeBase::compiled().unwrap();
    let mut rows: Vec<_> = (1..=9)
        .map(|seq| audit_row(seq, INSIDE, &["api", "web", "web"]))
        .collect();
    rows.push(audit_row(10, LOWER_EDGE, &["web"]));
    rows.push(audit_row(1, INSIDE, &["web", "api"]));
    rows.push(audit_row(11, "2026-01-03T23:59:59.999Z", &["api", "web"]));
    rows.push(audit_row(
        12,
        "2026-01-07T01:00:00.000001+01:00",
        &["api", "web"],
    ));
    for (seq, key, value) in [
        (13, "phase", json!("result")),
        (14, "decision", json!("deny")),
        (15, "actor", json!({"class": "ai", "label": "agent"})),
        (16, "dry_run", json!(true)),
        (17, "op", json!("stop")),
        (18, "targets", json!([])),
        (22, "phase", json!("dry_run")),
    ] {
        let mut row = audit_row(seq, INSIDE, &["api", "web"]);
        row[key] = value;
        rows.push(row);
    }
    let result_only = json!({"v": 1, "seq":19,"ts":INSIDE,"phase":"result","ok":true});
    rows.push(result_only);
    rows.push(audit_row(20, INSIDE, &["invalid\napp"]));
    rows.push(audit_row(0, INSIDE, &["api", "web"]));
    rows.push(audit_row(21, "invalid timestamp", &["api", "web"]));
    rows.push(json!(42));

    let lines = rows
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    let array = json!(rows).to_string();
    let mut reversed = rows;
    reversed.reverse();
    for input in [&array, &lines, &json!(reversed).to_string()] {
        let mut evidence = oxidepm_adapter_explainer::advisor::Evidence::at(NOW);
        evidence.add_audit(input).unwrap();
        assert_eq!(
            serde_json::to_value(evidence.recommend(&kb)).unwrap(),
            json!({
                "suggestions": [{
                    "advice_id": "manual-restarts",
                    "adapter": "watch",
                    "app": "web",
                    "count": 10,
                    "threshold": 10,
                    "window_days": 3,
                    "why": "If you restart after file changes, Watch can restart the app when its files change.",
                    "evidence_ids": ["audit:1", "audit:10", "audit:2", "audit:3", "audit:4",
                                     "audit:5", "audit:6", "audit:7", "audit:8", "audit:9"],
                    "evidence_total": 10
                }],
                "invalid_audit_rows": 5,
                "invalid_sent_rows": 0,
                "omitted_suggestions": 0
            })
        );
    }
}

#[test]
fn malformed_audit_rows_are_counted_without_echoing_them() {
    let kb = KnowledgeBase::compiled().unwrap();
    let mut evidence = oxidepm_adapter_explainer::advisor::Evidence::at(NOW);
    for n in 0..400 {
        let mut row = audit_row(n + 1, INSIDE, &["web"]);
        let text = format!("private free text {n}\n\u{1b}{}", "x".repeat(n as usize));
        match n % 4 {
            0 => row["ts"] = json!(text),
            1 => row["op"] = json!(text),
            2 => row["actor"] = json!([text]),
            _ => row["targets"] = json!([{"name": text}]),
        }
        evidence.add_audit(&row.to_string()).unwrap();
    }
    evidence.add_audit("malformed audit row\n\t\n").unwrap();
    assert!(evidence.add_audit("[{").is_err());
    let report = serde_json::to_value(evidence.recommend(&kb)).unwrap();
    assert_eq!(report["invalid_audit_rows"], 301);
    assert_eq!(report["suggestions"], json!([]));
    assert!(!report.to_string().contains("private free text"));
}

#[test]
fn advice_bounds_shown_groups_and_evidence_ids() {
    use oxidepm_adapter_explainer::advisor::Evidence;

    let mut evidence = Evidence::at(NOW);
    let mut rows = Vec::new();
    for seq in 1..=20 {
        let app = format!("worker-{seq:02}");
        rows.push(audit_row(seq, INSIDE, &["main", &app]));
    }
    evidence.add_audit(&json!(rows).to_string()).unwrap();
    let kb = KnowledgeBase::parse(
        r#"
[[rules]]
id = "restart"
pattern = "manual_restart"
threshold = 1
window_days = 3
adapter = "watch"
why = "Watch for file changes."
"#,
    )
    .unwrap();
    let report = serde_json::to_value(evidence.recommend(&kb)).unwrap();
    assert_eq!(report["omitted_suggestions"], 5);
    let shown = report["suggestions"].as_array().unwrap();
    assert_eq!(shown.len(), 16);
    assert_eq!(shown[0]["app"], "main");
    assert_eq!(shown[0]["count"], 20);
    assert_eq!(shown[0]["evidence_total"], 20);
    assert_eq!(shown[0]["evidence_ids"].as_array().unwrap().len(), 16);
    assert_eq!(shown[15]["app"], "worker-15");
}
fn sent_row(sequence: u64, kind: &str, app: u32, first_seen: u64, transition: &str) -> Value {
    let mut row: Value =
        serde_json::from_str(include_str!("fixtures/advisor/sent-row.json")).unwrap();
    row["sequence"] = json!(sequence);
    row["at"] = json!(first_seen + 2000);
    row["transition"] = json!(transition);
    row["item"]["id"] = json!(format!("{kind}:{app}"));
    row["item"]["kind"] = json!(kind);
    row["item"]["subject"] = json!(app);
    row["item"]["evidence_ids"] = json!([format!("event:{sequence}")]);
    row["item"]["first_seen"] = json!(first_seen);
    row["item"]["last_seen"] = json!(first_seen + 2000);
    row
}

fn record_bundle(row: &Value, created: u64) -> oxidepm_adapter_explainer::Bundle {
    use oxidepm_adapter_explainer::{Builder, RawItem};

    let record = serde_json::from_value(row.clone()).unwrap();
    let mut builder = Builder::new();
    builder.item(RawItem::from_record(&record));
    builder.build(created)
}

#[test]
fn recent_bundle_reads_leave_fresh_state_absent_and_refuse_corruption() {
    use oxidepm_adapter_explainer::BundleStore;

    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    assert!(BundleStore::recent_read_only(&state).unwrap().is_empty());
    assert!(!state.exists());

    let store = BundleStore::open(&state).unwrap();
    let bundle_dir = state.join("bundles");
    assert!(BundleStore::recent_read_only(&state).unwrap().is_empty());
    assert_eq!(std::fs::read_dir(&bundle_dir).unwrap().count(), 0);
    let sent = sent_row(1, "crash_loop", 7, NOW - 5000, "NEW");
    let bundle = record_bundle(&sent, NOW);
    store.write(&bundle).unwrap();
    assert_eq!(
        BundleStore::recent_read_only(&state).unwrap(),
        vec![bundle.clone()]
    );
    let path = bundle_dir.join(format!("{}.json", bundle.bundle_id));
    std::fs::write(&path, b"damaged bundle").unwrap();
    assert!(BundleStore::recent_read_only(&state).is_err());
    std::fs::remove_file(bundle_dir.join("manifest.lock")).unwrap();
    assert!(BundleStore::recent_read_only(&state).is_err());
    assert!(!bundle_dir.join("manifest.lock").exists());
}

#[test]
fn sent_records_and_bundles_share_new_item_identity_and_use_first_seen() {
    use oxidepm_adapter_explainer::{advisor::Evidence, BundleStore};

    let dir = tempfile::tempdir().unwrap();
    let store = BundleStore::open(dir.path()).unwrap();
    let day = 86_400_000;
    let first = sent_row(1, "crash_loop", 7, NOW - day, "NEW");
    let second = sent_row(2, "crash_loop", 7, NOW - 2 * day, "NEW");
    let third = sent_row(3, "crash_loop", 7, NOW - 7 * day, "NEW");
    let mut legacy = record_bundle(&third, NOW);
    legacy.items[0].transition = None;
    legacy.bundle_id = legacy.compute_id();
    for bundle in [
        record_bundle(&first, NOW),
        record_bundle(&second, NOW),
        legacy,
    ] {
        store.write(&bundle).unwrap();
    }
    let kb = KnowledgeBase::compiled().unwrap();
    let mut evidence = Evidence::at(NOW);
    evidence.add_retained(dir.path()).unwrap();
    let mut missing = third.clone();
    missing.as_object_mut().unwrap().remove("transition");
    let mut old = sent_row(4, "crash_loop", 7, NOW - 7 * day - 1, "NEW");
    old["at"] = json!(NOW);
    let rows = json!({"result": [
        first, first, missing, old,
        sent_row(5, "crash_loop", 7, NOW - 3 * day, "WORSENING"),
        sent_row(6, "crash_loop", 7, NOW - 4 * day, "RESOLVED"),
        sent_row(7, "crash_loop", 7, NOW - 5 * day, "UNKNOWN"),
        sent_row(8, "crash_loop", 8, NOW - day, "NEW"),
        sent_row(9, "crash_loop", 7, NOW + 1, "NEW")
    ]});
    evidence.add_sent(&rows.to_string()).unwrap();
    assert_eq!(
        serde_json::to_value(evidence.recommend(&kb)).unwrap()["suggestions"],
        json!([])
    );
    evidence.add_sent(&json!([third]).to_string()).unwrap();
    assert_eq!(
        serde_json::to_value(evidence.recommend(&kb)).unwrap()["suggestions"],
        json!([{
            "advice_id": "repeated-crash-loops", "adapter": "notifier", "app": "app:7",
            "count": 3, "threshold": 3, "window_days": 7,
            "why": "Send recurring crash-loop alerts to a chat channel.",
            "docs": "https://oxidepm.com/docs/adapters/notifier",
            "evidence_total": 3, "evidence_ids": ["event:1", "event:2", "event:3"]
        }])
    );
}

#[test]
fn sent_threshold_needs_one_valid_reference_and_disk_is_host_wide() {
    use oxidepm_adapter_explainer::advisor::Evidence;

    let mut evidence = Evidence::at(NOW);
    let unsupported: Vec<_> = (1..=5)
        .map(|seq| {
            let mut row = sent_row(seq, "unhealthy", 7, NOW - seq * 2500, "NEW");
            row["item"]["evidence_ids"] = json!(["not a token"]);
            row
        })
        .collect();
    evidence.add_sent(&json!(unsupported).to_string()).unwrap();
    let kb = KnowledgeBase::compiled().unwrap();
    assert_eq!(
        serde_json::to_value(evidence.recommend(&kb)).unwrap()["suggestions"],
        json!([])
    );

    let healthy_ref = sent_row(5, "unhealthy", 7, NOW - 5 * 2500, "NEW");
    evidence
        .add_sent(&json!([healthy_ref]).to_string())
        .unwrap();
    let mut disks: Vec<_> = (1..=2)
        .map(|seq| sent_row(seq, "disk", 7, NOW - seq * 5000, "NEW"))
        .collect();
    for (row, mount) in disks.iter_mut().zip(["/mnt/work a", "/mnt/work b"]) {
        row["item"]["subject"] = json!(mount);
        row["item"]["id"] = json!(format!("disk:{mount}"));
    }
    let dir = tempfile::tempdir().unwrap();
    let store = oxidepm_adapter_explainer::BundleStore::open(dir.path()).unwrap();
    store.write(&record_bundle(&disks[0], NOW)).unwrap();
    evidence.add_retained(dir.path()).unwrap();
    evidence.add_sent(&json!(disks).to_string()).unwrap();
    let report = serde_json::to_value(evidence.recommend(&kb)).unwrap();
    assert_eq!(report["suggestions"].as_array().unwrap().len(), 1);
    assert_eq!(report["suggestions"][0]["count"], 5);
    assert_eq!(report["suggestions"][0]["evidence_ids"], json!(["event:5"]));

    let disk_kb = KnowledgeBase::parse(
        r#"
[[rules]]
id = "disk-pattern"
pattern = "disk_floor_repeat"
threshold = 2
window_days = 7
adapter = "notifier"
why = "Disk floor alerts keep recurring."
"#,
    )
    .unwrap();
    let report = serde_json::to_value(evidence.recommend(&disk_kb)).unwrap();
    assert_eq!(report["suggestions"][0]["count"], 2);
    assert_eq!(
        report["suggestions"][0]["evidence_ids"],
        json!(["event:1", "event:2"])
    );
    assert!(report["suggestions"][0].get("app").is_none());
}

#[test]
fn advice_rejects_positional_sentinel_rows() {
    use oxidepm_adapter_explainer::advisor::Evidence;

    let rows: Vec<_> = (1..=3)
        .map(|seq| {
            let row = sent_row(seq, "crash_loop", 7, NOW - seq * 5000, "NEW");
            json!(["NEW", row["item"]])
        })
        .collect();
    let mut evidence = Evidence::at(NOW);
    evidence.add_sent(&json!(rows).to_string()).unwrap();
    let kb = KnowledgeBase::compiled().unwrap();
    let report = serde_json::to_value(evidence.recommend(&kb)).unwrap();
    assert_eq!(report["invalid_sent_rows"], 3);
    assert_eq!(report["suggestions"], json!([]));
}
