use std::fs;
use std::io;
use std::path::PathBuf;
use std::process::Command;

use oxidepm_adapter_proto::messages::{ActorView, InvokeParams};
use oxidepm_adapter_runs::verbs::{execute, Reply};

struct Project {
    root: tempfile::TempDir,
    cwd: PathBuf,
    state: PathBuf,
    source: PathBuf,
}

impl Project {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let cwd = root.path().join("project");
        let state = root.path().join("state");
        let source = root.path().join("source");
        for path in [&cwd, &state, &source] {
            fs::create_dir(path).unwrap();
        }
        let project = Self {
            root,
            cwd,
            state,
            source,
        };
        project.git(&["init", "--quiet"]);
        fs::write(project.source.join("checked.txt"), "plain\nPLANTED_VALUE\n").unwrap();
        project.git(&["add", "checked.txt"]);
        project.git(&["commit", "--quiet", "-m", "Add fixture"]);
        project
    }

    fn git(&self, args: &[&str]) -> String {
        let program = oxidepm_adapter_runs::exec::resolve("git", &self.source).unwrap();
        let output = Command::new(program)
            .args(args)
            .env_clear()
            .env("HOME", self.root.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_AUTHOR_NAME", "Fixture")
            .env("GIT_AUTHOR_EMAIL", "fixture@example.test")
            .env("GIT_COMMITTER_NAME", "Fixture")
            .env("GIT_COMMITTER_EMAIL", "fixture@example.test")
            .current_dir(&self.source)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().into()
    }

    fn spec(&self, source: &str, script: &str, config: &str, step: &str) {
        let argv = serde_json::to_string(&["sh", "-c", script]).unwrap();
        fs::write(self.cwd.join("fresh.toml"), format!(
            "name = 'fixture'\nsource = {}\n{config}\n[[steps]]\nid = 'smoke'\nargv = {argv}\ntimeout_secs = 5\npass_line = '^OK$'\n{step}",
            serde_json::to_string(source).unwrap(),
        )).unwrap();
    }

    fn local_spec(&self, script: &str, config: &str, step: &str) {
        self.spec(self.source.to_str().unwrap(), script, config, step);
    }

    fn call(&self, dry_run: bool, options: &[&str]) -> io::Result<Reply> {
        execute(
            &self.state,
            &InvokeParams {
                verb: "runs-fresh".into(),
                argv: ["clone", "fresh.toml"]
                    .into_iter()
                    .chain(options.iter().copied())
                    .map(str::to_owned)
                    .collect(),
                cwd: self.cwd.to_str().unwrap().into(),
                dry_run,
                actor: ActorView {
                    class: "human".into(),
                    label: "cli".into(),
                },
                tty: false,
            },
        )
    }
}

#[test]
fn previews_the_local_clone_without_creating_state() {
    let project = Project::new();
    project.local_spec("echo OK", "", "");
    let reply = project.call(true, &[]).unwrap();
    assert_eq!(reply.exit_code, 0, "{}", reply.text);
    assert_eq!(reply.data["dry_run"], true);
    assert_eq!(reply.data["source"], project.source.to_str().unwrap());
    assert_eq!(reply.data["steps"][0]["id"], "smoke");
    assert_eq!(fs::read_dir(&project.state).unwrap().count(), 0);
}

#[test]
fn refuses_remote_sources_and_non_repositories() {
    let project = Project::new();
    for source in [
        "https://example.test/repo",
        "ssh://example.test/repo",
        "git@example.test:repo",
        "example.test:repo",
    ] {
        project.spec(source, "echo OK", "", "");
        let error = project.call(true, &[]).unwrap_err();
        assert!(error.to_string().contains("local repository"), "{error}");
    }
    project.spec(project.cwd.to_str().unwrap(), "echo OK", "", "");
    let error = project.call(true, &[]).unwrap_err();
    assert!(error.to_string().contains(".git"), "{error}");
}
