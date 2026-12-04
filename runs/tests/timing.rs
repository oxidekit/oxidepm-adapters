use std::fs;
use std::io;
use std::os::unix::fs::symlink;
use std::path::PathBuf;

use oxidepm_adapter_proto::messages::{ActorView, InvokeParams};
use oxidepm_adapter_runs::verbs::{execute, Reply};

const SPEC: &str = r#"
name = "build"
rounds = 2
timeout_secs = 4

[baseline]
argv = ["sh", "-c", "echo OK; touch started"]
ok_line = "^OK$"

[candidate]
argv = ["sh", "-c", "echo OK"]
ok_line = "^OK$"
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
        fs::write(cwd.join("pair.toml"), SPEC).unwrap();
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
                verb: "runs-timing".into(),
                cwd: self.cwd.to_str().unwrap().into(),
                argv: argv.iter().map(|arg| (*arg).into()).collect(),
                dry_run,
                actor: ActorView {
                    class: "cli".into(),
                    label: "fixture".into(),
                },
                tty: false,
            },
        )
    }
}

#[test]
fn dry_run_validates_the_pair_and_starts_nothing() {
    let project = Project::new();
    let reply = project
        .call(&["pair", "pair.toml", "--rounds", "1"], true)
        .unwrap();
    assert_eq!(reply.exit_code, 0);
    assert_eq!(reply.data["dry_run"], true);
    assert_eq!(reply.data["rounds"], 1);
    assert!(!project.cwd.join("started").exists());
    assert_eq!(fs::read_dir(&project.state).unwrap().count(), 0);
}

#[test]
fn refuses_unknown_keys_and_out_of_range_options() {
    let project = Project::new();
    for (spec, expected) in [
        (format!("unexpected = true\n{SPEC}"), "unknown field"),
        (SPEC.replace("rounds = 2", "rounds = 21"), "rounds"),
        (
            SPEC.replace("timeout_secs = 4", "timeout_secs = 1501"),
            "timeout_secs",
        ),
        (
            SPEC.replace("rounds = 2", "rounds = 2\nmax_load = nan"),
            "max_load",
        ),
        (
            SPEC.replace("rounds = 2", "rounds = 2\nsettle_secs = 61"),
            "settle_secs",
        ),
        (
            SPEC.replace("argv = [\"sh\", \"-c\", \"echo OK\"]", "argv = []"),
            "argv",
        ),
        (SPEC.replace("^OK$", "["), "ok_line"),
    ] {
        fs::write(project.cwd.join("pair.toml"), spec).unwrap();
        let error = project.call(&["pair", "pair.toml"], true).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert!(error.to_string().contains(expected), "{error}");
    }
    fs::write(project.cwd.join("pair.toml"), SPEC).unwrap();
    let error = project
        .call(&["pair", "pair.toml", "--rounds", "21"], true)
        .unwrap_err();
    assert!(error.to_string().contains("rounds"), "{error}");
}

#[test]
fn refuses_specs_and_arm_directories_outside_the_project() {
    let project = Project::new();
    let outside = project.state.join("outside.toml");
    fs::write(&outside, SPEC).unwrap();
    symlink(&outside, project.cwd.join("escape.toml")).unwrap();
    symlink(&project.state, project.cwd.join("escape")).unwrap();
    let error = project.call(&["pair", "escape.toml"], true).unwrap_err();
    assert!(error.to_string().contains("outside"), "{error}");

    let spec = SPEC.replace("[candidate]", "[candidate]\ndir = \"escape\"");
    fs::write(project.cwd.join("pair.toml"), spec).unwrap();
    let error = project.call(&["pair", "pair.toml"], true).unwrap_err();
    assert!(error.to_string().contains("outside"), "{error}");
}
