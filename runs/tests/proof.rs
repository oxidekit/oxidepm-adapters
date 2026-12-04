use std::fs;
use std::io;
use std::path::PathBuf;

use oxidepm_adapter_proto::messages::{ActorView, InvokeParams};
use oxidepm_adapter_runs::verbs::{execute, Reply};
use serde_json::Value;

const SPEC: &str = r#"
name = "packaged"
source = "fixture-v1"
tree = "tree-v1"

[[rows]]
id = "game"
argv = ["sh", "-c", "echo READY; touch started"]
timeout_secs = 5

[[expect]]
id = "ready"
kind = "must"
text = "READY"
"#;

struct Project {
    _root: tempfile::TempDir,
    cwd: PathBuf,
    state: PathBuf,
}

impl Project {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let cwd = root.path().join("project");
        let state = root.path().join("state");
        fs::create_dir(&cwd).unwrap();
        fs::create_dir(&state).unwrap();
        Self {
            _root: root,
            cwd,
            state,
        }
    }

    fn call(&self, argv: &[&str], dry_run: bool) -> io::Result<Reply> {
        execute(
            &self.state,
            &InvokeParams {
                verb: "runs-proof".into(),
                cwd: self.cwd.to_str().unwrap().into(),
                argv: argv.iter().map(|arg| (*arg).into()).collect(),
                dry_run,
                actor: ActorView {
                    class: "human".into(),
                    label: "cli".into(),
                },
                tty: false,
            },
        )
    }

    fn spec(&self, spec: &str) {
        fs::write(self.cwd.join("proof.toml"), spec).unwrap();
    }
}

#[test]
fn dry_run_lists_the_plan_without_starting_a_command_or_creating_state() {
    let project = Project::new();
    project.spec(SPEC);
    let reply = project.call(&["run", "proof.toml"], true).unwrap();
    assert_eq!(reply.exit_code, 0);
    assert_eq!(reply.data["dry_run"], true);
    assert_eq!(reply.data["rows"][0]["id"], "game");
    assert!(!project.cwd.join("started").exists());
    assert_eq!(fs::read_dir(&project.state).unwrap().count(), 0);
}

#[test]
fn refuses_unknown_proof_levels_and_invalid_expectations() {
    let project = Project::new();
    for (spec, expected) in [
        (
            format!("proof_level = 'player-seen'\n{SPEC}"),
            "unknown field",
        ),
        (
            SPEC.replace("id = \"ready\"", "id = \"Bad ID\""),
            "expect id",
        ),
        (
            SPEC.replace("text = \"READY\"", "pattern = \"(a{1000}){1000}\""),
            "expect ready",
        ),
        (
            SPEC.replace("timeout_secs = 5", "timeout_secs = 3301"),
            "timeout_secs",
        ),
        (
            SPEC.replace("text = \"READY\"", "text = \"READY\"\npattern = \"READY\""),
            "one of",
        ),
        (
            SPEC.replace("kind = \"must\"", "kind = \"order\"\nafter = \"later\""),
            "earlier expect",
        ),
    ] {
        project.spec(&spec);
        let error = project.call(&["run", "proof.toml"], true).unwrap_err();
        assert!(
            error.to_string().contains(expected),
            "{error} should mention {expected}"
        );
    }
}

#[test]
fn expands_profiles_in_declared_row_order() {
    let project = Project::new();
    let spec = SPEC.replace(
        "timeout_secs = 5",
        "timeout_secs = 5\nprofile = ['keys', 'pad']",
    ) + "\n[[profile]]\nname = 'pad'\n[[profile]]\nname = 'keys'\n";
    project.spec(&spec);
    let reply = project.call(&["run", "proof.toml"], true).unwrap();
    assert_eq!(reply.data["rows"][0]["profile"], "keys");
    assert_eq!(reply.data["rows"][1]["profile"], "pad");
    assert_ne!(reply.data["rows"][0]["profile"], Value::Null);
}

#[test]
fn matches_must_forbidden_order_and_count_by_line() {
    use oxidepm_adapter_runs::caps::Ended;
    use oxidepm_adapter_runs::proof::{evaluate, RowLog, Spec};

    let project = Project::new();
    let spec = Spec::parse(
        format!(
            "{SPEC}
[[expect]]
id = 'unsafe'
kind = 'must_not'
text = 'HIDDEN OUTPUT'
[[expect]]
id = 'entered'
kind = 'order'
pattern = '^ENTER'
after = 'ready'
[[expect]]
id = 'frames'
kind = 'count'
text = 'FRAME'
min = 2
max = 3
"
        )
        .as_bytes(),
        &project.cwd,
    )
    .unwrap();
    let path = project.cwd.join("log");
    let logs = [RowLog {
        id: "game".into(),
        profile: None,
        exit: Ended::Exited(0),
        log_path: path.clone(),
    }];
    for (contents, expected) in [
        ("READY\nENTER\nFRAME\nFRAME\n", vec![]),
        ("READY\nENTER\nFRAME FRAME\n", vec![("frames", 4)]),
        (
            "ENTER\nREADY\nHIDDEN OUTPUT\nFRAME\nFRAME\nFRAME\nFRAME\n",
            vec![("unsafe", 2), ("entered", 3), ("frames", 4)],
        ),
        ("ENTER\nFRAME\nFRAME\n", vec![("ready", 1), ("entered", 3)]),
        ("ENTER READY\nFRAME\nFRAME\n", vec![("entered", 3)]),
    ] {
        fs::write(&path, contents).unwrap();
        let result = evaluate(&spec, &logs);
        assert_eq!(result.proof_level, "bot-proven");
        assert_eq!(result.passed, expected.is_empty());
        assert_eq!(
            result.rows[0]
                .failures
                .iter()
                .map(|failure| (
                    failure.expect_id.as_deref().unwrap(),
                    failure.pattern_index.unwrap()
                ))
                .collect::<Vec<_>>(),
            expected,
        );
        assert!(!serde_json::to_string(&result)
            .unwrap()
            .contains("HIDDEN OUTPUT"));
    }
}

#[test]
fn long_lines_cannot_hide_incomplete_marker_evidence() {
    use oxidepm_adapter_runs::caps::Ended;
    use oxidepm_adapter_runs::line_judge::FailureCode;
    use oxidepm_adapter_runs::proof::{evaluate, RowLog, Spec};

    let project = Project::new();
    let spec = Spec::parse(SPEC.as_bytes(), &project.cwd).unwrap();
    let path = project.cwd.join("log");
    fs::write(&path, format!("READY\n{}\n", "x".repeat(2 * 1024 * 1024))).unwrap();
    let result = evaluate(
        &spec,
        &[RowLog {
            id: "game".into(),
            profile: None,
            exit: Ended::Exited(0),
            log_path: path,
        }],
    );
    assert!(!result.passed);
    assert_eq!(
        result.rows[0].failures[0].code,
        FailureCode::ProofLogIncomplete
    );
}

#[test]
fn requires_a_must_expect_for_each_row_and_reports_exit_status() {
    use oxidepm_adapter_runs::caps::{CapKind, Ended};
    use oxidepm_adapter_runs::line_judge::FailureCode;
    use oxidepm_adapter_runs::proof::{evaluate, RowLog, Spec};

    let project = Project::new();
    let spec = Spec::parse(
        SPEC.split("[[expect]]").next().unwrap().as_bytes(),
        &project.cwd,
    )
    .unwrap();
    let path = project.cwd.join("log");
    fs::write(&path, "READY\n").unwrap();
    for (exit, code) in [
        (Ended::Exited(0), FailureCode::NoPassLineDeclared),
        (Ended::Exited(1), FailureCode::NonzeroExit),
        (Ended::Signaled(15), FailureCode::Signaled),
        (Ended::Capped(CapKind::Wall), FailureCode::Capped),
    ] {
        let result = evaluate(
            &spec,
            &[RowLog {
                id: "game".into(),
                profile: None,
                exit,
                log_path: path.clone(),
            }],
        );
        assert!(!result.passed);
        assert_eq!(result.rows[0].failures[0].code, code);
    }
}

#[test]
fn packaged_fixture_produces_a_checksummed_bot_proof_and_reports_missing_and_forbidden_markers() {
    let project = Project::new();
    let fixture = oxidepm_runtime_testkit::fixtures::unreal_fixture("fake-packaged-game");
    let program = project.cwd.join("packaged");
    fs::copy(fixture, &program).unwrap();
    let spec = SPEC.replace(
        "[\"sh\", \"-c\", \"echo READY; touch started\"]",
        "[\"sh\", \"./packaged\"]",
    );
    for (mode, forbidden, failure) in [
        ("success", "", None),
        ("missing-marker", "", Some("ready")),
        ("success", "SECRET LINE", Some("forbidden")),
    ] {
        let spec = spec.replace(
            "timeout_secs = 5",
            &format!("timeout_secs = 5\nenv = {{ FAKE_MODE = '{mode}', FAKE_MARKER = 'READY', FAKE_FORBIDDEN_MARKER = '{forbidden}' }}"),
        ) + "\n[[expect]]\nid = 'forbidden'\nkind = 'must_not'\ntext = 'SECRET LINE'\n";
        project.spec(&spec);
        let reply = project.call(&["run", "proof.toml"], false).unwrap();
        assert_eq!(reply.data["proof_level"], "bot-proven");
        assert_eq!(reply.exit_code, i32::from(failure.is_some()));
        if let Some(id) = failure {
            assert_eq!(reply.data["rows"][0]["failures"][0]["expect_id"], id);
            assert!(reply.text.contains(id));
        }
        assert!(!reply.text.contains("SECRET LINE"));
        let summary = project.state.join(reply.data["summary"].as_str().unwrap());
        let bytes = fs::read(summary).unwrap();
        assert_eq!(
            reply.data["summary_sha256"],
            oxidepm_runtime_testkit::hex(&bytes)
        );
        let summary: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(summary["proof_level"], "bot-proven");
        assert_eq!(summary["source_id"], "fixture-v1");
        assert_eq!(summary["tree_hash"], "tree-v1");
        assert_eq!(
            summary["verdict"],
            if failure.is_some() { "FAIL" } else { "PASS" }
        );
        let log = project
            .state
            .join(summary["rows"][0]["log"].as_str().unwrap());
        assert_eq!(
            summary["rows"][0]["log_sha256"],
            oxidepm_runtime_testkit::hex(&fs::read(log).unwrap())
        );
    }
}

#[test]
fn applies_profile_marks_only_to_the_matching_invocation() {
    let project = Project::new();
    let spec =
        SPEC.replace(
            "echo READY; touch started",
            "echo READY; echo $DEVICE; echo $1; echo $DEVICE >> started",
        )
        .replace(
            "timeout_secs = 5",
            "timeout_secs = 5\nprofile = ['keys', 'pad']",
        ) + r#"
[[profile]]
name = "keys"
env = { DEVICE = "keyboard" }
extra_argv = ["fixture", "keys glyph"]

[[profile]]
name = "pad"
env = { DEVICE = "controller" }
extra_argv = ["fixture", "wrong glyph"]

[[expect]]
id = "keys_glyph"
kind = "must"
text = "keys glyph"
profile = "keys"

[[expect]]
id = "pad_glyph"
kind = "must"
text = "pad glyph"
profile = "pad"
"#;
    project.spec(&spec);
    let reply = project.call(&["run", "proof.toml"], false).unwrap();
    assert_eq!(reply.exit_code, 1);
    assert_eq!(reply.data["rows"][0]["profile"], "keys");
    assert_eq!(reply.data["rows"][0]["failures"], serde_json::json!([]));
    assert_eq!(reply.data["rows"][1]["profile"], "pad");
    assert_eq!(
        reply.data["rows"][1]["failures"][0]["expect_id"],
        "pad_glyph"
    );
    assert_eq!(
        fs::read_to_string(project.cwd.join("started")).unwrap(),
        "keyboard\ncontroller\n"
    );
}
