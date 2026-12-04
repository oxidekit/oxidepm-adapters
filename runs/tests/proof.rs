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
