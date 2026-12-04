use std::fs::{self, FileTimes};
use std::io;
use std::os::unix::fs::{symlink, DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};

use oxidepm_adapter_proto::messages::{ActorView, InvokeParams};
use oxidepm_adapter_runs::verbs::{execute, Reply};
use serde_json::Value;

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

    fn report(&self, reply: &Reply) -> Value {
        let bytes = fs::read(self.state.join(reply.data["summary"].as_str().unwrap())).unwrap();
        assert_eq!(
            reply.data["summary_sha256"],
            oxidepm_runtime_testkit::hex(&bytes)
        );
        serde_json::from_slice(&bytes).unwrap()
    }

    fn run_dir(&self, reply: &Reply) -> PathBuf {
        self.state.join(reply.data["run_dir"].as_str().unwrap())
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

#[test]
fn clean_clone_passes_with_the_source_tree_and_is_removed() {
    let project = Project::new();
    project.local_spec("test -f checked.txt && echo OK", "", "");
    let reply = project.call(false, &[]).unwrap();
    assert_eq!(reply.exit_code, 0, "{}", reply.text);
    let summary = project.report(&reply);
    assert_eq!(summary["verdict"], "PASS");
    assert_eq!(summary["source_id"], project.git(&["rev-parse", "HEAD"]));
    assert_eq!(
        summary["tree_hash"],
        project.git(&["rev-parse", "HEAD^{tree}"])
    );
    assert!(!project.run_dir(&reply).exists());
}

#[test]
fn untracked_output_fails_status_and_the_clone_is_removed() {
    let project = Project::new();
    project.local_spec("touch build-output; echo OK", "", "");
    let reply = project.call(false, &[]).unwrap();
    assert_eq!(reply.exit_code, 1, "{}", reply.text);
    let summary = project.report(&reply);
    assert_eq!(summary["rows"][2]["code"], "dirty_after_smoke");
    assert!(reply.text.contains("build-output"), "{}", reply.text);
    assert!(!project.run_dir(&reply).exists());
}

#[test]
fn clone_runs_without_remotes_templates_or_checkout_hooks() {
    let project = Project::new();
    let original_commit = project.git(&["rev-parse", "HEAD"]);
    fs::write(project.source.join("checked.txt"), "new revision\n").unwrap();
    project.git(&["add", "checked.txt"]);
    project.git(&["commit", "--quiet", "-m", "Update fixture"]);
    let hook = project.source.join(".git/hooks/post-checkout");
    fs::create_dir_all(hook.parent().unwrap()).unwrap();
    fs::write(&hook, "#!/bin/sh\ntouch hook-ran\n").unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();

    project.local_spec(
        r#"test -z "$(git remote)" && test ! -e .git/hooks/post-checkout && echo OK"#,
        "",
        "",
    );
    let reply = project
        .call(false, &["--commit", &original_commit, "--keep"])
        .unwrap();
    assert_eq!(reply.exit_code, 0, "{}", reply.text);
    assert_eq!(project.report(&reply)["source_id"], original_commit);
    let repo = project.run_dir(&reply).join("repo");
    assert_eq!(
        fs::read_to_string(repo.join("checked.txt")).unwrap(),
        "plain\nPLANTED_VALUE\n"
    );
    assert!(!repo.join("hook-ran").exists());
    assert!(!project.source.join("hook-ran").exists());
    assert!(reply
        .text
        .contains(project.run_dir(&reply).to_str().unwrap()));
}

#[test]
fn smoke_stops_after_a_forbidden_line() {
    let project = Project::new();
    project.local_spec("echo OK; echo BROKEN", "", "forbid = ['^BROKEN$']");
    let file = project.cwd.join("fresh.toml");
    let mut spec = fs::read_to_string(&file).unwrap();
    spec.push_str("\n[[steps]]\nid = 'later'\nargv = ['sh', '-c', 'echo OK']\ntimeout_secs = 5\npass_line = '^OK$'\n");
    fs::write(file, spec).unwrap();
    let reply = project.call(false, &[]).unwrap();
    assert_eq!(reply.exit_code, 1, "{}", reply.text);
    let summary = project.report(&reply);
    assert_eq!(summary["rows"][1]["code"], "forbidden_line");
    assert!(summary["rows"]
        .as_array()
        .unwrap()
        .iter()
        .all(|row| row["id"] != "later"));
    assert!(!project.run_dir(&reply).exists());
}

#[test]
fn scan_reports_only_the_tracked_path_line_and_pattern_number() {
    let project = Project::new();
    fs::write(
        project.cwd.join("patterns.txt"),
        "# check the fixture\n^PLANTED_\n",
    )
    .unwrap();
    project.local_spec("echo OK", "scan_list = 'patterns.txt'", "");
    let reply = project.call(false, &[]).unwrap();
    assert_eq!(reply.exit_code, 1, "{}", reply.text);
    let summary = project.report(&reply);
    assert_eq!(summary["rows"][3]["code"], "scan_hits");
    assert!(reply.text.contains("scan: 1 hits"), "{}", reply.text);
    assert_eq!(reply.data["hits"], serde_json::json!(["checked.txt:2:1"]));
    assert!(!reply.text.contains("PLANTED_VALUE"));
    assert!(!reply.data.to_string().contains("PLANTED_VALUE"));
}

fn private_directory(path: &Path) {
    fs::DirBuilder::new().mode(0o700).create(path).unwrap();
}

fn age_directory(path: &Path) {
    fs::File::open(path)
        .unwrap()
        .set_times(FileTimes::new().set_modified(SystemTime::now() - Duration::from_secs(3700)))
        .unwrap();
}

#[test]
fn stale_cleanup_leaves_recent_directories_and_never_follows_links() {
    let project = Project::new();
    private_directory(&project.state.join("runs"));
    let fresh = project.state.join("runs/fresh");
    private_directory(&fresh);
    let old = fresh.join("r00000000001-00000001");
    let recent = fresh.join("r00000000002-00000002");
    private_directory(&old);
    private_directory(&recent);
    fs::write(project.cwd.join("protected"), "keep").unwrap();
    symlink(&project.cwd, old.join("linked-child")).unwrap();
    symlink(&project.cwd, fresh.join("r00000000003-00000003")).unwrap();
    age_directory(&old);
    project.local_spec("echo OK", "", "");
    assert_eq!(project.call(false, &[]).unwrap().exit_code, 0);
    assert!(!old.exists());
    assert!(recent.is_dir());
    assert!(fs::symlink_metadata(fresh.join("r00000000003-00000003"))
        .unwrap()
        .is_symlink());
    assert_eq!(
        fs::read_to_string(project.cwd.join("protected")).unwrap(),
        "keep"
    );
}

#[test]
fn smoke_cannot_pass_after_moving_head() {
    let project = Project::new();
    let earlier = project.git(&["rev-parse", "HEAD"]);
    fs::write(project.source.join("checked.txt"), "second tree\n").unwrap();
    project.git(&["add", "checked.txt"]);
    project.git(&["commit", "--quiet", "-m", "Change fixture"]);
    project.local_spec(
        &format!("git checkout --quiet --detach {earlier} && echo OK"),
        "",
        "",
    );
    let reply = project.call(false, &[]).unwrap();
    assert_eq!(reply.exit_code, 1, "{}", reply.text);
    assert_eq!(project.report(&reply)["rows"][2]["code"], "tree_mismatch");
}

#[test]
fn the_daemon_runs_git_in_the_fresh_clone_sandbox() {
    use oxidepm_runtime_testkit::{Adapter, Env};
    use std::io::Write;

    let env = Env::bare(&[]);
    let status = env.rpc(serde_json::json!({"type": "daemon_status"}));
    let enforced = status["sandbox"]["landlock_unix_connect"]
        .as_bool()
        .unwrap();
    if !enforced {
        writeln!(io::stderr().lock(), "Skipping fresh-clone daemon fixture: the daemon reports no pathname socket enforcement.").unwrap();
        return;
    }
    let package = Adapter::new(
        env!("CARGO_MANIFEST_DIR"),
        env!("CARGO_BIN_EXE_oxidepm-runs"),
    )
    .package();
    let archive = env.dir.path().join("runs.tar.gz");
    fs::write(&archive, &package.archive).unwrap();
    let imported = env.cli_raw(&[
        "adapter",
        "import",
        archive.to_str().unwrap(),
        "--sha256",
        &package.archive_sha,
    ]);
    assert_eq!(imported.code, 0, "{}", imported.all());
    let enabled = env.cli_raw(&[
        "adapter",
        "enable",
        "runs",
        "--accept",
        &package.fingerprint,
    ]);
    assert_eq!(
        enabled.code,
        0,
        "{}\n{}",
        enabled.all(),
        env.daemon_stderr()
    );

    let project = Project::new();
    project.local_spec("test -f checked.txt && echo OK", "", "");
    fs::copy(
        project.cwd.join("fresh.toml"),
        env.project().join("fresh.toml"),
    )
    .unwrap();
    let reply = env.cli_raw(&["--json", "runs-fresh", "clone", "fresh.toml"]);
    assert_eq!(reply.code, 0, "{}", reply.all());
    let data: Value = serde_json::from_str(&reply.stdout).unwrap();
    assert_eq!(data["result"]["verdict"], "PASS");
    let dir = env
        .adapter_state_dir("runs")
        .join(data["result"]["run_dir"].as_str().unwrap());
    assert!(!dir.exists());
}
