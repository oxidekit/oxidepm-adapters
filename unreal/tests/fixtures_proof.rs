use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};

use serde_json::{json, Value};

struct Project {
    _dir: tempfile::TempDir,
    cwd: PathBuf,
    state: PathBuf,
}

impl Project {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("project");
        let state = dir.path().join("state");
        fs::create_dir(&cwd).unwrap();
        fs::create_dir(&state).unwrap();
        Self {
            _dir: dir,
            cwd,
            state,
        }
    }

    fn invoke(&self, verb: &str, argv: &[&str], dry_run: bool) -> (i64, Value) {
        let mut adapter = Command::new(env!("CARGO_BIN_EXE_oxidepm-unreal"))
            .current_dir(&self.cwd)
            .env("OXIDEPM_ADAPTER_PROTOCOLS", "1")
            .env("OXIDEPM_HOME", &self.state)
            .env("FAKE_MODE", "nonzero")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut input = adapter.stdin.take().unwrap();
        let stdout = adapter.stdout.take().unwrap();
        for frame in [
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocols": [1],
                    "host": { "name": "oxidepmd", "version": env!("CARGO_PKG_VERSION") },
                    "adapter": { "name": "unreal", "version": env!("CARGO_PKG_VERSION") },
                    "kind": "tool",
                    "grant": { "level": "read", "scope": "all" },
                    "paths": { "state": self.state },
                    "limits": { "max_line": 262144, "max_in_flight": 32, "event_queue": 1024 }
                }
            }),
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "command.invoke",
                "params": {
                    "verb": verb, "argv": argv, "cwd": self.cwd, "dry_run": dry_run,
                    "actor": { "class": "local", "label": "test" }
                }
            }),
        ] {
            writeln!(input, "{frame}").unwrap();
        }
        let reply = BufReader::new(stdout)
            .lines()
            .map(|line| serde_json::from_str::<Value>(&line.unwrap()).unwrap())
            .find(|frame| frame["id"] == 2);
        drop(input);
        assert!(adapter.wait().unwrap().success());
        let reply = reply.expect("command response");
        let result = &reply["result"];
        (
            result["exit_code"].as_i64().expect("command exit code"),
            result["result"].clone(),
        )
    }
}

#[test]
fn the_manifest_routes_only_declared_verbs() {
    let manifest: Value = serde_json::from_str(include_str!("../manifest.json")).unwrap();
    let verbs = manifest["provides"]["verbs"].as_array().unwrap();
    assert_eq!(
        verbs
            .iter()
            .map(|verb| verb["name"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["unreal", "unreal-package", "unreal-fixture"]
    );
    assert!(verbs
        .iter()
        .all(|verb| verb["args_summary"].as_str().unwrap().len() <= 120));
    let fixture = &verbs[2];
    assert_eq!(verbs[1]["tier"], "dangerous");
    assert_eq!(fixture["args_summary"], "run SPEC");
    assert_eq!(fixture["tier"], "caution");
    assert_eq!(fixture["mode"], "relayed");
    assert_eq!(fixture["dry_run"], true);
    assert_eq!(fixture["writes"], true);
    assert_eq!(fixture["max_runtime_secs"], 3600);

    let project = Project::new();
    for (verb, usage) in [
        ("unreal", "usage: unreal "),
        ("unreal-package", "unreal-package retain"),
        ("unreal-fixture", "unreal-fixture run SPEC"),
    ] {
        let (code, result) = project.invoke(verb, &["--help"], true);
        assert_eq!(code, 0, "{result}");
        assert!(
            result["usage"].as_str().unwrap().contains(usage),
            "{result}"
        );
    }
    let (code, result) = project.invoke("unreal-other", &["--help"], true);
    assert_eq!(code, 2, "{result}");
    assert!(
        result["error"].as_str().unwrap().contains("unknown verb"),
        "{result}"
    );
}

const SPEC: &str = r#"
name = "game-smoke"
source = "fixture-build"
tree = "fixture-tree"

[[rows]]
id = "boot"
unreal = "game"
exe = "Game.sh"
timeout_secs = 5

[[expect]]
id = "ready"
kind = "must"
text = "FIXTURE_MARKER: PASS"

[[expect]]
id = "no_fatal"
kind = "must_not"
text = "FATAL:"
"#;

fn install_fixture(path: &std::path::Path, fixture: &str, setup: &str) {
    use std::os::unix::fs::PermissionsExt;

    let fixtures = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(
        path,
        format!(
            "#!/bin/sh\n{setup}\nexec \"{}\" \"$@\"\n",
            fixtures.join(fixture).display()
        ),
    )
    .unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

impl Project {
    fn game(&self, setup: &str) {
        install_fixture(&self.cwd.join("Game.sh"), "fake-packaged-game", setup);
    }

    fn fixture(&self, spec: &str, dry_run: bool) -> (i64, Value) {
        fs::write(self.cwd.join("fixture.toml"), spec).unwrap();
        self.invoke("unreal-fixture", &["run", "fixture.toml"], dry_run)
    }
}

#[test]
fn packaged_fixture_reports_named_missing_and_forbidden_checks() {
    let project = Project::new();
    for (setup, check, failure) in [
        (
            "export FAKE_MODE=missing-marker",
            "ready",
            "pass_line_missing",
        ),
        (
            "export FAKE_FORBIDDEN_MARKER='FATAL: test'",
            "no_fatal",
            "forbidden_line",
        ),
    ] {
        project.game(setup);
        let (code, result) = project.fixture(SPEC, false);
        assert_eq!(code, 1, "{result}");
        assert_eq!(result["verdict"], "FAIL");
        assert_eq!(result["proof_level"], "bot-proven");
        assert_eq!(result["rows"][0]["failures"][0]["expect_id"], check);
        assert_eq!(result["rows"][0]["failures"][0]["code"], failure);
    }
}

#[test]
fn passing_fixture_writes_a_checksummed_bot_proven_summary() {
    use sha2::{Digest, Sha256};

    let project = Project::new();
    project.game("test -z \"${FAKE_MODE+x}\" || exit 17");
    let (code, result) = project.fixture(SPEC, false);
    assert_eq!(code, 0, "{result}");
    assert_eq!(result["verdict"], "PASS");
    assert_eq!(result["proof_level"], "bot-proven");
    let bytes = fs::read(result["summary"].as_str().unwrap()).unwrap();
    assert_eq!(
        result["summary_sha256"],
        format!("{:x}", Sha256::digest(&bytes))
    );
    let summary: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(summary["schema"], "runs-summary");
    assert_eq!(summary["proof_level"], "bot-proven");
    assert_eq!(summary["source_id"], "fixture-build");
    assert_eq!(summary["tree_hash"], "fixture-tree");
    let row = &summary["rows"][0];
    let log = fs::read(row["log"].as_str().unwrap()).unwrap();
    assert_eq!(row["log_sha256"], format!("{:x}", Sha256::digest(&log)));
}

#[test]
fn game_profiles_scope_environment_arguments_and_expectations() {
    let project = Project::new();
    fs::create_dir(project.cwd.join("scenes")).unwrap();
    project.game(
        r#"
test "${PWD##*/}" = scenes || exit 18
for arg do last=$arg; done
printf 'device=%s arg=%s\n' "$DEVICE" "$last"
"#,
    );
    let spec = SPEC.replace(
        "timeout_secs = 5",
        r#"timeout_secs = 5
dir = "scenes"
argv = ["-fixture"]
env = { DEVICE = "keyboard" }
profile = ["keyboard", "controller"]

[[profile]]
name = "keyboard"
extra_argv = ["keys"]

[[profile]]
name = "controller"
env = { DEVICE = "controller" }
extra_argv = ["pad"]

[[expect]]
id = "keyboard_glyph"
kind = "must"
text = "device=keyboard arg=keys"
profile = "keyboard"

[[expect]]
id = "controller_glyph"
kind = "must"
text = "device=controller arg=pad"
profile = "controller""#,
    );
    let (code, result) = project.fixture(&spec, false);
    assert_eq!(code, 0, "{result}");
    assert_eq!(result["rows"][0]["profile"], "keyboard");
    assert_eq!(result["rows"][1]["profile"], "controller");
    assert_eq!(result["rows"][0]["failures"], json!([]));
    assert_eq!(result["rows"][1]["failures"], json!([]));

    let spec = spec.replace("device=controller arg=pad", "device=controller arg=wrong");
    let (code, result) = project.fixture(&spec, false);
    assert_eq!(code, 1, "{result}");
    assert_eq!(result["rows"][0]["failures"], json!([]));
    assert_eq!(
        result["rows"][1]["failures"][0]["expect_id"],
        "controller_glyph"
    );
}

#[test]
fn fixture_validates_the_whole_plan_before_starting() {
    use std::os::unix::fs::symlink;

    let project = Project::new();
    project.game("touch started");
    let outside = project.cwd.with_file_name("Outside.sh");
    install_fixture(&outside, "fake-packaged-game", "touch started");
    symlink(&outside, project.cwd.join("link.sh")).unwrap();
    for (spec, message) in [
        (
            format!("proof_level = 'player-seen'\n{SPEC}"),
            "proof_level",
        ),
        (
            SPEC.replace("exe = \"Game.sh\"", "exe = \"link.sh\""),
            "outside",
        ),
        (
            SPEC.replace("exe = \"Game.sh\"", "exe = \"../Outside.sh\""),
            "..",
        ),
        (
            SPEC.replace("timeout_secs = 5", "timeout_secs = 3301"),
            "timeout_secs",
        ),
        (
            SPEC.replace(
                "timeout_secs = 5",
                r#"timeout_secs = 5
argv = ["\u0000"]"#,
            ),
            "argv",
        ),
        (
            format!("{SPEC}\n[[rows]]\nid='extra'\nunreal='game'\nexe='missing'\ntimeout_secs=2"),
            "missing",
        ),
        (format!("{SPEC}\n#{}", "a".repeat(65536)), "64 KiB"),
    ] {
        let (code, result) = project.fixture(&spec, false);
        assert_eq!(code, 2, "{result}");
        assert!(
            result["error"].as_str().unwrap().contains(message),
            "{result}"
        );
    }
    for name in [
        "PATH",
        "HOME",
        "TMPDIR",
        "LD_PRELOAD",
        "BASH_ENV",
        "ENV",
        "DOTNET_NOLOGO",
    ] {
        let spec = SPEC.replace(
            "timeout_secs = 5",
            &format!("timeout_secs = 5\nprofile = ['pad']\n[[profile]]\nname = 'pad'\nenv = {{ {name} = 'override' }}"),
        );
        let (code, result) = project.fixture(&spec, false);
        assert_eq!(code, 2, "{result}");
        assert!(result["error"].as_str().unwrap().contains(name), "{result}");
    }
    let spec = project.cwd.join("linked.toml");
    let outside = project.cwd.with_file_name("outside.toml");
    fs::write(&outside, SPEC).unwrap();
    symlink(outside, spec).unwrap();
    let (code, result) = project.invoke("unreal-fixture", &["run", "linked.toml"], false);
    assert_eq!(code, 2, "{result}");
    assert!(
        result["error"].as_str().unwrap().contains("outside"),
        "{result}"
    );

    assert!(!project.cwd.join("started").exists());
    assert!(!project.cwd.join(".oxidepm").exists());
    assert_eq!(fs::read_dir(&project.state).unwrap().count(), 0);
}

#[test]
fn fixture_dry_run_only_previews_the_plan() {
    let project = Project::new();
    project.game("touch started");
    let (code, result) = project.fixture(SPEC, true);
    assert_eq!(code, 0, "{result}");
    assert_eq!(result["dry_run"], true);
    assert_eq!(result["rows"][0]["id"], "boot");
    assert_eq!(result["rows"][0]["kind"], "game");
    assert!(!project.cwd.join("started").exists());
    assert!(!project.cwd.join(".oxidepm").exists());
    assert_eq!(fs::read_dir(&project.state).unwrap().count(), 0);
}

#[test]
fn fixture_timeout_stops_its_process_group() {
    let project = Project::new();
    project.game("echo $$ > fixture.pid\nexport FAKE_MODE=hang");
    let spec = SPEC.replace("timeout_secs = 5", "timeout_secs = 1");
    let (code, result) = project.fixture(&spec, false);
    assert_eq!(code, 1, "{result}");
    assert_eq!(result["rows"][0]["failures"][0]["code"], "capped");
    let pid: i32 = fs::read_to_string(project.cwd.join("fixture.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(pid > 1);
    // SAFETY: signal zero only probes the group led by the recorded fixture child.
    let present = unsafe { libc::kill(-pid, 0) };
    assert_eq!(present, -1);
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::ESRCH)
    );
}

fn editor_spec(engine: &std::path::Path) -> String {
    SPEC.replace(
        "unreal = \"game\"\nexe = \"Game.sh\"",
        &format!(
        "unreal = 'editor-cmd'\nengine = {:?}\nproject = 'Sample.uproject'\ncommandlet = 'Smoke'",
        engine.to_str().unwrap()
    ),
    )
}

#[test]
fn daemon_routes_commandlet_fixtures_through_the_engine_gate() {
    use oxidepm_runtime_testkit::{Adapter, Env};

    let adapter = Adapter::new(
        env!("CARGO_MANIFEST_DIR"),
        env!("CARGO_BIN_EXE_oxidepm-unreal"),
    );
    let env = Env::new(&adapter);
    let status = env.rpc(json!({"type": "daemon_status"}));
    let sockets = status["sandbox"]["landlock_unix_connect"]
        .as_bool()
        .unwrap();
    writeln!(
        std::io::stderr().lock(),
        "Daemon reports pathname socket enforcement: {sockets}"
    )
    .unwrap();

    let engine = env.dir.path().join("engine");
    install_fixture(
        &engine.join("Engine/Binaries/Linux/UnrealEditor-Cmd"),
        "fake-editor-cmd",
        "export FAKE_ARGS_LOG=editor.args",
    );
    fs::write(env.project().join("Sample.uproject"), "{}").unwrap();
    fs::write(env.project().join("fixture.toml"), editor_spec(&engine)).unwrap();

    let run = env.cli(&["--json", "unreal-fixture", "run", "fixture.toml"]);
    assert_eq!(run.code, 0, "{}", run.all());
    let response: Value = serde_json::from_str(&run.stdout).unwrap();
    assert_eq!(response["result"]["verdict"], "PASS", "{response}");
    let args = fs::read_to_string(env.project().join("editor.args")).unwrap();
    assert!(args.contains("Sample.uproject\t-unattended"), "{args}");
    assert!(args.contains("\t-run=Smoke"), "{args}");
    assert!(env
        .adapter_state_dir("unreal")
        .join("unreal/locks/heavy-0.lock")
        .is_file());
}

const COMPARISON: &str = r#"
name = "package-startup"
baseline_exe = "Baseline.sh"
candidate_exe = "Candidate.sh"
timeout_secs = 5
ok_marker = "READY [A.B]"
args = ["-fixture"]
"#;

impl Project {
    fn packages(&self, baseline: &str, candidate: &str) {
        for (file, setup) in [("Baseline.sh", baseline), ("Candidate.sh", candidate)] {
            install_fixture(&self.cwd.join(file), "fake-packaged-game", setup);
        }
    }

    fn compare(&self, spec: &str, dry_run: bool) -> (i64, Value) {
        fs::write(self.cwd.join("compare.toml"), spec).unwrap();
        self.invoke("unreal-package", &["compare", "compare.toml"], dry_run)
    }
}

#[test]
fn comparison_dry_run_plans_both_arms_without_writes() {
    let project = Project::new();
    project.packages("touch started", "touch started");
    let (code, result) = project.compare(COMPARISON, true);
    assert_eq!(code, 0, "{result}");
    assert_eq!(result["dry_run"], true);
    assert_eq!(result["rounds"], 3);
    assert_eq!(
        result["baseline_exe"],
        project.cwd.join("Baseline.sh").to_str().unwrap()
    );
    assert_eq!(
        result["candidate_exe"],
        project.cwd.join("Candidate.sh").to_str().unwrap()
    );
    assert!(!project.cwd.join("started").exists());
    assert!(!project.cwd.join(".oxidepm").exists());
    assert_eq!(fs::read_dir(&project.state).unwrap().count(), 0);
}

#[test]
fn comparison_alternates_games_and_reports_missing_required_load() {
    let project = Project::new();
    let record = r#"
for arg do last=$arg; done
printf '%s %s\n' "${0##*/}" "$last" >> arms.txt
export FAKE_MARKER='READY [A.B]' FAKE_DELAY_SECONDS=0.01
"#;
    project.packages(record, record);
    let (code, result) = project.compare(&format!("{COMPARISON}\nmax_load = 2\n"), false);
    assert_eq!(code, 3, "{result}");
    assert_eq!(result["verdict"], "inconclusive");
    assert_eq!(result["host_metrics"], "unavailable");
    assert!(result["reason"]
        .as_str()
        .unwrap()
        .contains("missing required host metrics"));
    let arms = fs::read_to_string(project.cwd.join("arms.txt")).unwrap();
    assert_eq!(
        arms,
        "Baseline.sh -fixture\nCandidate.sh -fixture\n".repeat(3)
    );
    let runs = result["runs"].as_array().unwrap();
    assert_eq!(runs.len(), 6);
    assert!(runs
        .iter()
        .all(|run| run["bad"] == false && run["load_start"].is_null()));
    assert!(runs.iter().all(|run| run["log"]
        .as_str()
        .is_some_and(|path| std::path::Path::new(path).is_file())));
}

#[test]
fn comparison_requires_the_literal_marker_even_for_a_zero_exit() {
    let project = Project::new();
    project.packages(
        "export FAKE_MARKER='READY [A.B]'",
        "export FAKE_MARKER='READY A'",
    );
    let (code, result) = project.compare(&format!("{COMPARISON}\nrounds = 1\n"), false);
    assert_eq!(code, 3, "{result}");
    assert_eq!(result["verdict"], "inconclusive");
    assert_eq!(result["runs"][0]["bad"], false);
    assert_eq!(result["runs"][1]["bad"], true);
    assert!(result["reason"]
        .as_str()
        .unwrap()
        .contains("candidate round 1"));
    assert!(result["reason"].as_str().unwrap().contains("ok_marker"));
}

#[test]
fn comparison_rejects_invalid_specs_before_starting_either_arm() {
    use std::os::unix::fs::symlink;

    let project = Project::new();
    project.packages("touch started", "touch started");
    let outside = project.cwd.with_file_name("Outside.sh");
    install_fixture(&outside, "fake-packaged-game", "touch started");
    symlink(outside, project.cwd.join("linked.sh")).unwrap();
    for (invalid, message) in [
        (COMPARISON.replace("Candidate.sh", "linked.sh"), "outside"),
        (
            COMPARISON.replace("timeout_secs = 5", "timeout_secs = 0"),
            "timeout_secs",
        ),
        (format!("{COMPARISON}\nrounds = 21"), "rounds"),
        (format!("{COMPARISON}\nmax_load = nan"), "max_load"),
        (format!("{COMPARISON}\nnoise_pct = -1"), "noise_pct"),
        (COMPARISON.replace("READY [A.B]", ""), "ok_marker"),
        (format!("{COMPARISON}\n#{}", "a".repeat(65536)), "64 KiB"),
    ] {
        let (code, result) = project.compare(&invalid, false);
        assert_eq!(code, 2, "{result}");
        assert!(
            result["error"].as_str().unwrap().contains(message),
            "{result}"
        );
    }
    assert!(!project.cwd.join("started").exists());
    assert!(!project.cwd.join(".oxidepm").exists());
    assert_eq!(fs::read_dir(&project.state).unwrap().count(), 0);
}

#[test]
fn checked_examples_run_with_packaged_game_fixtures() {
    let project = Project::new();
    project.game("");
    project.packages("", "");

    let examples = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("examples");
    let fixture = fs::read_to_string(examples.join("fixture-sample.toml")).unwrap();
    let (code, result) = project.fixture(&fixture, false);
    assert_eq!(code, 0, "{result}");
    assert_eq!(result["verdict"], "PASS");
    assert_eq!(result["rows"].as_array().unwrap().len(), 2);

    let compare = fs::read_to_string(examples.join("compare-sample.toml")).unwrap();
    let (code, result) = project.compare(&compare, false);
    assert!(matches!(code, 0 | 1), "{result}");
    assert_eq!(result["host_metrics"], "unavailable");
    let runs = result["runs"].as_array().unwrap();
    assert_eq!(runs.len(), 6);
    assert!(runs.iter().all(|run| run["bad"] == false));
}
