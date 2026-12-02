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
