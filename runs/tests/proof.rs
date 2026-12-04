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
