use oxidepm_adapter_artifacts::judge::JudgeRules;
use oxidepm_adapter_artifacts::judge::RunResult;
use oxidepm_adapter_artifacts::judge::{
    evaluate, FileFacts, FileProblem, Judgement, ManifestCheck, ReasonCode, Verdict,
};
use oxidepm_adapter_artifacts::{manifest, protect::Reply};
use oxidepm_adapter_proto::messages::ActorView;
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
    assert_eq!(
        schema["properties"]["proof_class"]["enum"],
        json!(["bot-proven", "compiled", "unit", "integration", "container"])
    );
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

const JUDGE: &[&str] = &["judge", "run-result.json", "--rules", "judge.toml"];
const HISTORY: &[&str] = &["judge", "history"];
const VERIFY: &[&str] = &["judge", "verify"];

struct Workspace {
    dir: tempfile::TempDir,
    state: std::path::PathBuf,
    cwd: std::path::PathBuf,
}

impl Workspace {
    fn new() -> Self {
        use std::os::unix::fs::DirBuilderExt;

        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("project");
        let state = dir.path().join("state");
        std::fs::create_dir_all(cwd.join("out")).unwrap();
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&state)
            .unwrap();
        std::fs::write(cwd.join("run-result.json"), RESULT).unwrap();
        std::fs::write(cwd.join("judge.toml"), RULES).unwrap();
        std::fs::write(cwd.join("out/results.xml"), "test results").unwrap();
        Self { dir, state, cwd }
    }

    fn run(&self, args: &[&str]) -> Reply {
        self.invoke(args).unwrap()
    }

    fn invoke(&self, args: &[&str]) -> std::io::Result<Reply> {
        manifest::execute(
            &self.state,
            &self.cwd,
            &ActorView {
                class: "human".into(),
                label: "operator".into(),
            },
            false,
            args,
        )
    }

    fn set_counts(&self, suite: &str, total: u64, failed: u64) {
        let mut result = result_fixture();
        result["suite"] = json!(suite);
        result["tests"]["total"] = json!(total);
        result["tests"]["passed"] = json!(total - failed);
        result["tests"]["failed"] = json!(failed);
        std::fs::write(self.cwd.join("run-result.json"), result.to_string()).unwrap();
    }

    fn journal(&self) -> std::path::PathBuf {
        self.state.join("judge/judgements.jsonl")
    }
}

fn assert_reply(reply: &Reply, exit_code: i32, reason: &str) {
    assert_eq!(reply.exit_code, exit_code, "{}", reply.text);
    assert_eq!(reply.data["reasons"][0]["code"], reason, "{}", reply.text);
}

#[test]
fn a_pass_records_a_checksum_and_the_next_run_uses_its_total() {
    let workspace = Workspace::new();
    let passed = workspace.run(JUDGE);
    assert_eq!(passed.exit_code, 0, "{}", passed.text);
    assert_eq!(passed.data["proof_class"], "integration");
    assert_eq!(passed.data["evidence_ids"], json!([1]));
    assert_eq!(
        serde_json::from_str::<Value>(&passed.text).unwrap(),
        passed.data
    );

    workspace.set_counts("workspace.tests", 80, 0);
    let dropped = workspace.run(JUDGE);
    assert_reply(&dropped, 1, "dropped_tests");
    assert_eq!(dropped.data["evidence_ids"], json!([2]));

    use oxidepm_adapter_ledger::journal::hash;
    let history = workspace.run(HISTORY);
    let first = &history.data["records"][0];
    let second = &history.data["records"][1];
    assert_eq!(first["entry"]["result_sha256"], hash(RESULT));
    assert_eq!(first["entry"]["rules_sha256"], hash(RULES));
    assert_eq!(
        first["entry"]["tests"],
        json!({"passed": 120, "failed": 0, "total": 120})
    );
    assert_eq!(first["sha256"], passed.data["judgement_sha256"]);
    assert_eq!(second["entry"]["previous_sha256"], first["sha256"]);
    assert_eq!(
        workspace.run(VERIFY).data["judgement_sha256"],
        second["sha256"]
    );
}

#[test]
fn only_a_passing_run_updates_its_own_suite_baseline() {
    let workspace = Workspace::new();
    assert_eq!(workspace.run(JUDGE).exit_code, 0);
    workspace.set_counts("workspace.tests", 500, 3);
    assert_reply(&workspace.run(JUDGE), 1, "too_many_failures");
    workspace.set_counts("workspace.tests", 150, 0);
    assert_eq!(workspace.run(JUDGE).exit_code, 0);
    workspace.set_counts("workspace.tests", 120, 0);
    assert_reply(&workspace.run(JUDGE), 1, "dropped_tests");

    workspace.set_counts("other.tests", 80, 0);
    assert_reply(&workspace.run(JUDGE), 5, "suite_mismatch");
    std::fs::write(
        workspace.cwd.join("judge.toml"),
        std::str::from_utf8(RULES)
            .unwrap()
            .replace("workspace.tests", "other.tests"),
    )
    .unwrap();
    assert_eq!(workspace.run(JUDGE).exit_code, 0);
    let history = workspace.run(&["judge", "history", "--suite", "other.tests", "--after", "5"]);
    assert_eq!(history.data["records"].as_array().unwrap().len(), 1);
    assert_eq!(history.data["records"][0]["entry"]["sequence"], 6);
    assert_eq!(history.data["records"][0]["entry"]["tests"]["total"], 80);
}

#[test]
fn dry_run_does_not_create_a_history_or_change_the_baseline() {
    let workspace = Workspace::new();
    let preview = [
        "judge",
        "run-result.json",
        "--rules",
        "judge.toml",
        "--dry-run",
    ];
    let reply = workspace.run(&preview);
    assert_eq!(reply.exit_code, 0, "{}", reply.text);
    assert_eq!(reply.data["evidence_ids"], json!([]));
    assert!(reply.data["judgement_sha256"].is_null());
    assert_eq!(workspace.run(VERIFY).data["records"], 0);
    assert!(!workspace.state.join("judge").exists());

    workspace.set_counts("workspace.tests", 80, 0);
    assert_eq!(workspace.run(JUDGE).exit_code, 0);
    let log = std::fs::read(workspace.journal()).unwrap();
    workspace.set_counts("workspace.tests", 500, 0);
    assert_eq!(workspace.run(&preview).exit_code, 0);
    assert_eq!(std::fs::read(workspace.journal()).unwrap(), log);
    workspace.set_counts("workspace.tests", 80, 0);
    assert_eq!(workspace.run(JUDGE).exit_code, 0);
}

#[test]
fn rejects_escaping_paths_and_unreadable_or_oversized_inputs() {
    use std::fs;
    use std::io::ErrorKind;
    use std::os::unix::fs::symlink;

    let workspace = Workspace::new();
    for args in [
        ["judge", "../result.json", "--rules", "judge.toml"],
        ["judge", "run-result.json", "--rules", "../judge.toml"],
    ] {
        assert_eq!(
            workspace.invoke(&args).unwrap_err().kind(),
            ErrorKind::InvalidInput
        );
    }
    fs::remove_file(workspace.cwd.join("run-result.json")).unwrap();
    assert_reply(&workspace.run(JUDGE), 5, "unreadable_result");
    let outside = workspace.dir.path().join("elsewhere.json");
    fs::write(&outside, RESULT).unwrap();
    symlink(outside, workspace.cwd.join("run-result.json")).unwrap();
    assert_reply(&workspace.run(JUDGE), 5, "unreadable_result");
    fs::remove_file(workspace.cwd.join("run-result.json")).unwrap();
    fs::write(
        workspace.cwd.join("run-result.json"),
        vec![b' '; 256 * 1024 + 1],
    )
    .unwrap();
    assert_reply(&workspace.run(JUDGE), 5, "result_too_large");
    let mut result = result_fixture();
    result["results_file"] = json!("../unseen");
    fs::write(workspace.cwd.join("run-result.json"), result.to_string()).unwrap();
    assert_reply(&workspace.run(JUDGE), 5, "invalid_result");
    fs::write(workspace.cwd.join("run-result.json"), RESULT).unwrap();
    fs::write(
        workspace.cwd.join("judge.toml"),
        std::str::from_utf8(RULES)
            .unwrap()
            .replace("[]", "[\"../unseen\"]"),
    )
    .unwrap();
    assert_reply(&workspace.run(JUDGE), 5, "invalid_rules");
    fs::write(workspace.cwd.join("judge.toml"), vec![b' '; 16 * 1024 + 1]).unwrap();
    assert_reply(&workspace.run(JUDGE), 5, "rules_too_large");
    fs::remove_file(workspace.cwd.join("judge.toml")).unwrap();
    assert_reply(&workspace.run(JUDGE), 5, "unreadable_rules");
    let history = workspace.run(HISTORY);
    assert!(history.data["records"][0]["entry"]["result_sha256"].is_null());
    assert!(history.data["records"][3]["entry"]["result_sha256"].is_string());
    assert_eq!(
        history.data["records"][6]["entry"]["suite"],
        "workspace.tests"
    );
}

#[test]
fn checks_the_results_file_type_and_mtime_without_writing_it() {
    use std::fs::{self, File, FileTimes};
    use std::os::unix::fs::symlink;
    use std::time::{Duration, UNIX_EPOCH};

    let workspace = Workspace::new();
    let path = workspace.cwd.join("out/results.xml");
    let started = UNIX_EPOCH + Duration::from_millis(1000);
    let file = File::open(&path).unwrap();
    file.set_times(FileTimes::new().set_modified(started - Duration::from_millis(1)))
        .unwrap();
    assert_reply(&workspace.run(JUDGE), 1, "stale_results");
    file.set_times(FileTimes::new().set_modified(started))
        .unwrap();
    assert_eq!(workspace.run(JUDGE).exit_code, 0);
    assert_eq!(fs::read_to_string(&path).unwrap(), "test results");
    assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), started);
    fs::remove_file(&path).unwrap();
    assert_reply(&workspace.run(JUDGE), 5, "missing_results_file");
    let outside = workspace.dir.path().join("elsewhere.xml");
    fs::write(&outside, "test results").unwrap();
    symlink(&outside, &path).unwrap();
    assert_reply(&workspace.run(JUDGE), 5, "results_file_not_regular");
}

#[test]
fn checks_manifest_entries_against_files_read_only() {
    use std::fs;

    let workspace = Workspace::new();
    let root_args = [
        "judge",
        "run-result.json",
        "--rules",
        "judge.toml",
        "--root",
        "project",
    ];
    fs::write(
        workspace.cwd.join("judge.toml"),
        std::str::from_utf8(RULES)
            .unwrap()
            .replace("[]", "[\"out/evidence.txt\"]"),
    )
    .unwrap();
    workspace.run(&["root", "add", "project"]);
    assert_reply(&workspace.run(JUDGE), 5, "manifest_root_required");
    assert_reply(&workspace.run(&root_args), 1, "manifest_entry_missing");
    let path = workspace.cwd.join("out/evidence.txt");
    fs::write(&path, "before").unwrap();
    workspace.run(&["add", "--root", "project", "out/evidence.txt"]);
    let journal = workspace.state.join("manifests/project/manifest.jsonl");
    let before = fs::read(&journal).unwrap();
    assert_eq!(workspace.run(&root_args).exit_code, 0);
    fs::write(&path, "edited").unwrap();
    assert_reply(&workspace.run(&root_args), 1, "manifest_entry_mismatch");
    fs::remove_file(path).unwrap();
    assert_reply(&workspace.run(&root_args), 1, "manifest_entry_missing");
    assert_eq!(fs::read(journal).unwrap(), before);
}

#[test]
fn verify_detects_an_edited_record_and_a_missing_tail() {
    use std::fs;

    let workspace = Workspace::new();
    workspace.run(JUDGE);
    let first = fs::read_to_string(workspace.journal()).unwrap();
    workspace.run(JUDGE);
    let complete = fs::read_to_string(workspace.journal()).unwrap();
    let edited = complete.replacen("\"verdict\":\"pass\"", "\"verdict\":\"fail\"", 1);
    for damaged in [edited, first] {
        fs::write(workspace.journal(), &damaged).unwrap();
        assert!(workspace
            .invoke(VERIFY)
            .unwrap_err()
            .to_string()
            .contains("judgement history line"));
        assert_reply(&workspace.run(JUDGE), 5, "judgement_history_unavailable");
        assert_eq!(fs::read_to_string(workspace.journal()).unwrap(), damaged);
    }
}

#[test]
fn readers_leave_a_partial_append_for_the_next_live_invocation() {
    use std::fs;
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;

    let workspace = Workspace::new();
    let path = workspace.journal();
    let head = workspace.state.join("judge/judgements.head");
    assert_eq!(workspace.run(JUDGE).exit_code, 0);
    let first = fs::read(&path).unwrap();
    let saved = fs::read(&head).unwrap();
    assert_eq!(workspace.run(JUDGE).exit_code, 0);
    let two = fs::read(&path).unwrap();
    let second = &two[first.len()..];
    let staged = workspace.state.join("judge/judgements.pending");
    fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&staged)
        .unwrap()
        .write_all(second)
        .unwrap();
    let partial = &two[..first.len() + second.len() / 2];
    fs::write(&path, partial).unwrap();
    fs::write(&head, saved).unwrap();
    assert!(workspace.invoke(VERIFY).is_err());
    let dry = workspace.run(&[
        "judge",
        "run-result.json",
        "--rules",
        "judge.toml",
        "--dry-run",
    ]);
    assert_reply(&dry, 5, "judgement_history_unavailable");
    assert_eq!(fs::read(&path).unwrap(), partial);
    let reply = workspace.run(JUDGE);
    assert_eq!(reply.exit_code, 0, "{}", reply.text);
    assert_eq!(reply.data["evidence_ids"], json!([3]));
    assert_eq!(workspace.run(VERIFY).data["records"], 3);
    assert!(!staged.exists());
}
