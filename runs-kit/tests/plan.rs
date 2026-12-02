use oxidepm_adapter_runs_kit::plan::Plan;
use serde_json::{json, Value};

#[test]
fn digest_uses_sorted_keys_at_every_depth() {
    let first: Value = serde_json::from_str(r#"{"host":"box","args":[{"z":1,"a":2}]}"#).unwrap();
    let second: Value = serde_json::from_str(r#"{"args":[{"a":2,"z":1}],"host":"box"}"#).unwrap();
    let first = Plan::new("runs.deploy", "Deploy", first).unwrap();
    let second = Plan::new("runs.deploy", "Deploy", second).unwrap();
    assert_eq!(first.digest(), second.digest());
    assert_eq!(first.digest().len(), 64);
    assert_eq!(
        first.digest(),
        "562cb93560217a4f23ab735b1ae79dc890c94d690f5c9d57f03beae41c34eacd"
    );
}

#[test]
fn digest_binds_kind_subject_and_all_fields() {
    let fields = json!({"host":"box","args":["sync","/release"]});
    let plan = Plan::new("runs.deploy", "Deploy", fields.clone()).unwrap();
    for other in [
        Plan::new("runs.publish", "Deploy", fields.clone()).unwrap(),
        Plan::new("runs.deploy", "Publish", fields).unwrap(),
        Plan::new(
            "runs.deploy",
            "Deploy",
            json!({"host":"other","args":["sync","/release"]}),
        )
        .unwrap(),
        Plan::new(
            "runs.deploy",
            "Deploy",
            json!({"host":"box","args":["/release","sync"]}),
        )
        .unwrap(),
        Plan::new(
            "runs.deploy",
            "Deploy",
            json!({"host":"box","args":["sync","/other"]}),
        )
        .unwrap(),
    ] {
        assert_ne!(plan.digest(), other.digest());
    }
}

#[test]
fn cleans_subject_before_limiting_its_length() {
    let expected = "é".repeat(256);
    let subject = format!("\n\u{061c}\u{200f}\u{202e}\u{2067}\u{2028}\u{009b}{expected}tail");
    let clean = Plan::new("runs.deploy", &expected, Value::Null).unwrap();
    let plan = Plan::new("runs.deploy", &subject, Value::Null).unwrap();
    assert_eq!(plan.subject, expected);
    assert_eq!(plan.digest(), clean.digest());
    let literal = Plan { subject, ..plan };
    assert_eq!(literal.digest(), clean.digest());
}

#[test]
fn validates_lowercase_kind_syntax() {
    for bad in [
        "",
        "ab",
        "0ab",
        "Runs.deploy",
        "runs-deploy",
        "runs_foo",
        "runs.é",
        &"a".repeat(33),
    ] {
        assert!(Plan::new(bad, "Deploy", Value::Null).is_err(), "{bad}");
    }
    for good in ["abc", "runs.deploy2", &"a".repeat(32)] {
        assert!(Plan::new(good, "Deploy", Value::Null).is_ok(), "{good}");
    }
}
