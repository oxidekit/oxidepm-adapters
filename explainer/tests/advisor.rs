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
