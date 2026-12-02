use oxidepm_adapter_artifacts::judge::JudgeRules;
use oxidepm_adapter_artifacts::judge::RunResult;
use serde_json::{json, Value};

const RESULT: &[u8] = include_bytes!("fixtures/judge/run-result.json");
const RESULT_SCHEMA: &str = include_str!("../schemas/run-result.schema.json");

fn result_fixture() -> Value {
    serde_json::from_slice(RESULT).unwrap()
}

#[test]
fn result_fixture_matches_the_closed_schema() {
    let schema: Value = serde_json::from_str(RESULT_SCHEMA).unwrap();
    let fixture = result_fixture();
    check_schema_fields(&schema, &fixture);
    assert_eq!(schema["properties"]["schema"]["const"], 1);
    assert_eq!(RunResult::parse(RESULT).unwrap().tests.total, 120);
}

#[test]
fn rejects_invalid_results() {
    assert!(RunResult::parse(&vec![b' '; 256 * 1024 + 1]).is_err());
    assert!(RunResult::parse(&[0xff]).is_err());
    for (field, value) in [
        ("unknown", json!(true)),
        ("schema", json!(2)),
        ("suite", json!("bad suite")),
        ("finished", json!(999)),
        ("exit_code", json!(2147483648_i64)),
        ("notes", json!("two\nlines")),
        ("notes", Value::Null),
        ("survivors", json!(-1)),
        ("results_file", json!("../outside.xml")),
        ("results_file", json!("/results.xml")),
        ("proof_class", json!("unknown")),
    ] {
        let mut result = result_fixture();
        result[field] = value;
        assert!(
            RunResult::parse(&serde_json::to_vec(&result).unwrap()).is_err(),
            "{field}"
        );
    }
    for (field, value) in [
        ("unknown", json!(true)),
        ("passed", json!(119)),
        ("failed", json!(u64::MAX)),
    ] {
        let mut result = result_fixture();
        result["tests"][field] = value;
        assert!(
            RunResult::parse(&serde_json::to_vec(&result).unwrap()).is_err(),
            "{field}"
        );
    }
}

fn check_schema_fields(schema: &Value, data: &Value) {
    if let Some(object) = data.as_object() {
        assert_eq!(schema["type"], "object");
        assert_eq!(schema["additionalProperties"], false);
        for required in schema["required"].as_array().unwrap() {
            assert!(object.contains_key(required.as_str().unwrap()));
        }
        for (key, value) in object {
            check_schema_fields(&schema["properties"][key], value);
        }
    } else if let Some(array) = data.as_array() {
        assert_eq!(schema["type"], "array");
        for item in array {
            check_schema_fields(&schema["items"], item);
        }
    } else {
        assert!(!schema.is_null(), "{data}");
        if let Some(values) = schema["enum"].as_array() {
            assert!(values.contains(data));
        }
        match schema["type"].as_str().unwrap() {
            "integer" => assert!(data.is_u64() || data.is_i64()),
            "string" => assert!(data.is_string()),
            "boolean" => assert!(data.is_boolean()),
            kind => panic!("unexpected schema type {kind}"),
        }
    }
}

const RULES: &[u8] = include_bytes!("fixtures/judge/judge.toml");
const RULES_SCHEMA: &str = include_str!("../schemas/judge-rules.schema.json");

#[test]
fn rules_fixture_matches_the_closed_schema() {
    let schema: Value = serde_json::from_str(RULES_SCHEMA).unwrap();
    let fixture: toml::Value = toml::from_str(std::str::from_utf8(RULES).unwrap()).unwrap();
    check_schema_fields(&schema, &serde_json::to_value(fixture).unwrap());
    let rules = JudgeRules::parse(RULES).unwrap();
    assert!(rules.results_file_required && rules.results_newer_than_start && rules.no_survivors);
    assert_eq!(rules.min_total, Some(80));
}

#[test]
fn rules_default_to_zero_failures_errors_and_drop() {
    let rules = JudgeRules::parse(b"suite = \"test\"\nmax_proof_class = \"unit\"").unwrap();
    assert_eq!(
        (rules.max_failed, rules.max_errors, rules.allow_drop_percent),
        (0, 0, 0)
    );
    assert!(rules.no_drop_below_last_pass);
    assert!(!rules.results_file_required && !rules.results_newer_than_start && !rules.no_survivors);
    assert!(rules.min_total.is_none());
    assert!(rules.required_manifest_entries.is_empty());
}

#[test]
fn rejects_invalid_rules() {
    assert!(JudgeRules::parse(&vec![b' '; 16 * 1024 + 1]).is_err());
    assert!(JudgeRules::parse(&[0xff]).is_err());
    assert!(JudgeRules::parse(b"suite = \"test\"").is_err());
    let base = "suite = \"test\"\nmax_proof_class = \"unit\"\n";
    for extra in [
        "unknown = true",
        "max_failed = -1",
        "max_errors = \"0\"",
        "allow_drop_percent = 101",
        "no_survivors = 0",
        "required_manifest_entries = [\"../outside\"]",
        "required_manifest_entries = [\"/outside\"]",
    ] {
        assert!(
            JudgeRules::parse(format!("{base}{extra}").as_bytes()).is_err(),
            "{extra}"
        );
    }
}
