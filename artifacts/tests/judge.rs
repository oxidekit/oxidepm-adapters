use oxidepm_adapter_artifacts::judge::JudgeRules;
use oxidepm_adapter_artifacts::judge::RunResult;
use oxidepm_adapter_artifacts::judge::{
    evaluate, FileFacts, FileProblem, Judgement, ManifestCheck, ReasonCode, Verdict,
};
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

struct Facts {
    results: Result<i128, FileProblem>,
    manifest: ManifestCheck,
}

impl Default for Facts {
    fn default() -> Self {
        Self {
            results: Ok(1000),
            manifest: ManifestCheck::Matches,
        }
    }
}

impl FileFacts for Facts {
    fn results_mtime(&mut self, path: &str) -> Result<i128, FileProblem> {
        assert_eq!(path, "out/results.xml");
        self.results
    }

    fn manifest_entries(&mut self, paths: &[String]) -> ManifestCheck {
        assert_eq!(paths, ["out/evidence.txt"]);
        self.manifest
    }
}

fn run_input() -> RunResult {
    RunResult::parse(RESULT).unwrap()
}

fn rules_input() -> JudgeRules {
    JudgeRules::parse(RULES).unwrap()
}

fn assert_reason(judgement: Judgement, verdict: Verdict, reason: ReasonCode) {
    assert_eq!(judgement.verdict, verdict, "{judgement:?}");
    assert_eq!(judgement.reasons.len(), 1, "{judgement:?}");
    assert_eq!(judgement.reasons[0].code, reason, "{judgement:?}");
}

#[test]
fn zero_exit_with_failed_tests_fails() {
    let mut result = run_input();
    result.tests.passed -= 3;
    result.tests.failed = 3;
    let rules = rules_input();
    assert_reason(
        evaluate(&result, &rules, None, &mut Facts::default()),
        Verdict::Fail,
        ReasonCode::TooManyFailures,
    );
}

#[test]
fn exit_code_and_error_limit_are_checked_before_file_facts() {
    let mut result = run_input();
    result.exit_code = 7;
    result.tests.passed -= 1;
    result.tests.errors = 1;
    let mut rules = rules_input();
    let mut facts = Facts {
        results: Err(FileProblem::Missing),
        ..Facts::default()
    };
    assert_reason(
        evaluate(&result, &rules, None, &mut facts),
        Verdict::Fail,
        ReasonCode::NonzeroExit,
    );
    result.exit_code = 0;
    assert_reason(
        evaluate(&result, &rules, None, &mut facts),
        Verdict::Fail,
        ReasonCode::TooManyErrors,
    );
    rules.max_errors = 1;
    assert_reason(
        evaluate(&result, &rules, None, &mut facts),
        Verdict::Inconclusive,
        ReasonCode::MissingResultsFile,
    );
    result.suite = "another.suite".into();
    result.exit_code = 7;
    assert_reason(
        evaluate(&result, &rules, None, &mut facts),
        Verdict::Inconclusive,
        ReasonCode::SuiteMismatch,
    );
}

#[test]
fn required_results_are_inconclusive_when_missing_and_fail_when_stale() {
    let mut result = run_input();
    let mut rules = rules_input();
    let mut facts = Facts {
        results: Err(FileProblem::Missing),
        ..Facts::default()
    };
    assert_reason(
        evaluate(&result, &rules, None, &mut facts),
        Verdict::Inconclusive,
        ReasonCode::MissingResultsFile,
    );
    result.results_file = None;
    rules.results_file_required = false;
    assert_reason(
        evaluate(&result, &rules, None, &mut facts),
        Verdict::Inconclusive,
        ReasonCode::MissingResultsFile,
    );
    result.results_file = Some("out/results.xml".into());
    facts.results = Ok(999);
    let judgement = evaluate(&result, &rules, None, &mut facts);
    assert_eq!(judgement.reasons[0].text, "stale results");
    assert_reason(judgement, Verdict::Fail, ReasonCode::StaleResults);
    facts.results = Ok(1000);
    assert_eq!(
        evaluate(&result, &rules, None, &mut facts).verdict,
        Verdict::Pass
    );
}

#[test]
fn zero_tests_and_counts_below_the_minimum_fail() {
    let mut result = run_input();
    result.tests.total = 79;
    result.tests.passed = 79;
    let mut rules = rules_input();
    assert_reason(
        evaluate(&result, &rules, None, &mut Facts::default()),
        Verdict::Fail,
        ReasonCode::BelowMinimumTotal,
    );
    rules.min_total = None;
    result.tests.total = 0;
    result.tests.passed = 0;
    assert_reason(
        evaluate(&result, &rules, None, &mut Facts::default()),
        Verdict::Fail,
        ReasonCode::ZeroTests,
    );
}

#[test]
fn the_drop_percentage_uses_an_inclusive_boundary_without_rounding() {
    let mut result = run_input();
    let mut rules = rules_input();
    rules.min_total = None;
    rules.allow_drop_percent = 20;
    result.tests.total = 80;
    result.tests.passed = 80;
    let mut facts = Facts::default();
    assert_eq!(
        evaluate(&result, &rules, Some(100), &mut facts).verdict,
        Verdict::Pass
    );
    assert_reason(
        evaluate(&result, &rules, Some(101), &mut facts),
        Verdict::Fail,
        ReasonCode::DroppedTests,
    );
    rules.no_drop_below_last_pass = false;
    assert_eq!(
        evaluate(&result, &rules, Some(u64::MAX), &mut facts).verdict,
        Verdict::Pass
    );
}

#[test]
fn reported_survivors_fail_and_a_missing_required_count_is_inconclusive() {
    let mut result = run_input();
    let mut rules = rules_input();
    result.survivors = Some(2);
    let mut facts = Facts::default();
    assert_reason(
        evaluate(&result, &rules, None, &mut facts),
        Verdict::Fail,
        ReasonCode::SurvivorsReported,
    );
    rules.no_survivors = false;
    assert_reason(
        evaluate(&result, &rules, None, &mut facts),
        Verdict::Fail,
        ReasonCode::SurvivorsReported,
    );
    rules.no_survivors = true;
    result.survivors = None;
    let judgement = evaluate(&result, &rules, None, &mut facts);
    assert_eq!(judgement.reasons[0].text, "survivor count not given");
    assert_reason(
        judgement,
        Verdict::Inconclusive,
        ReasonCode::SurvivorCountNotGiven,
    );
    rules.no_survivors = false;
    assert_eq!(
        evaluate(&result, &rules, None, &mut facts).verdict,
        Verdict::Pass
    );
}

#[test]
fn manifest_entries_must_exist_and_match() {
    let result = run_input();
    let mut rules = rules_input();
    rules.required_manifest_entries = vec!["out/evidence.txt".into()];
    let mut facts = Facts::default();
    assert_eq!(
        evaluate(&result, &rules, None, &mut facts).verdict,
        Verdict::Pass
    );
    for (manifest, verdict, reason) in [
        (
            ManifestCheck::Missing,
            Verdict::Fail,
            ReasonCode::ManifestEntryMissing,
        ),
        (
            ManifestCheck::Mismatch,
            Verdict::Fail,
            ReasonCode::ManifestEntryMismatch,
        ),
        (
            ManifestCheck::RootRequired,
            Verdict::Inconclusive,
            ReasonCode::ManifestRootRequired,
        ),
        (
            ManifestCheck::Unavailable,
            Verdict::Inconclusive,
            ReasonCode::ManifestUnavailable,
        ),
    ] {
        facts.manifest = manifest;
        assert_reason(evaluate(&result, &rules, None, &mut facts), verdict, reason);
    }
}

#[test]
fn caps_machine_proof_classes_without_upgrading_them() {
    use oxidepm_adapter_artifacts::judge::ProofClass::*;

    let classes = [
        BotProven,
        Compiled,
        Unit,
        Integration,
        Container,
        PlayerSeen,
        OwnerSeen,
    ];
    let mut result = run_input();
    let mut rules = rules_input();
    for (claim_index, claim) in classes[..5].iter().enumerate() {
        result.proof_class = *claim;
        for (cap_index, cap) in classes.iter().enumerate() {
            rules.max_proof_class = *cap;
            let judgement = evaluate(&result, &rules, None, &mut Facts::default());
            assert_eq!(judgement.verdict, Verdict::Pass);
            assert_eq!(
                judgement.proof_class,
                Some(classes[claim_index.min(cap_index)]),
                "{claim:?} capped at {cap:?}"
            );
        }
    }
}

#[test]
fn human_proof_claims_are_inconclusive() {
    use oxidepm_adapter_artifacts::judge::ProofClass::*;

    let mut result = run_input();
    let mut rules = rules_input();
    rules.max_proof_class = OwnerSeen;
    for claim in [PlayerSeen, OwnerSeen] {
        result.proof_class = claim;
        let judgement = evaluate(&result, &rules, None, &mut Facts::default());
        assert_eq!(judgement.proof_class, None);
        assert_reason(
            judgement,
            Verdict::Inconclusive,
            ReasonCode::HumanProofClassNotJudged,
        );
    }
}
