//! The unreal adapter against the real `oxidepmd` and `oxidepm`, with the fake engine programs
//! of `tests/fixtures`: the `unreal` command runs them in the adapter's sandbox, and the
//! `unreal` runtime has the daemon run them.

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;

use oxidepm_runtime_testkit::{wait_for, Adapter, Env};
use serde_json::{json, Value};

fn adapter() -> &'static Adapter {
    static ADAPTER: OnceLock<Adapter> = OnceLock::new();
    ADAPTER.get_or_init(|| {
        Adapter::new(
            env!("CARGO_MANIFEST_DIR"),
            env!("CARGO_BIN_EXE_oxidepm-unreal"),
        )
    })
}

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

/// A fake engine with its own scratch directory and the knobs of the fixtures in `fake.env`.
struct Engine {
    dir: tempfile::TempDir,
    args_log: PathBuf,
}

impl Engine {
    /// `args_log` is where the fixtures record their arguments; the adapter's sandbox only lets
    /// a program write inside the project directory, so it has to be there.
    fn new(args_log: Option<PathBuf>, mode: &str, extra_env: &str, prologue: &str) -> Engine {
        let base = std::env::var_os("TMPDIR").unwrap_or_else(|| "/var/tmp".into());
        let dir = tempfile::tempdir_in(base).unwrap();
        let root = dir.path().canonicalize().unwrap();
        let engine = root.join("engine");
        fs::create_dir_all(engine.join("Engine/Build")).unwrap();
        fs::write(
            engine.join("Engine/Build/Build.version"),
            r#"{"MajorVersion": 5, "MinorVersion": 5, "PatchVersion": 1}"#,
        )
        .unwrap();
        let args_log = args_log.unwrap_or_else(|| root.join("args.log"));
        let env = format!(
            "FAKE_MODE={mode}\nFAKE_ARGS_LOG={}\nexport FAKE_MODE FAKE_ARGS_LOG\n{extra_env}\n",
            args_log.display()
        );
        for (rel, fixture) in [
            ("Engine/Build/BatchFiles/Linux/Build.sh", "fake-ubt"),
            ("Engine/Build/BatchFiles/RunUAT.sh", "fake-uat"),
            ("Engine/Binaries/Linux/UnrealEditor-Cmd", "fake-editor-cmd"),
        ] {
            let path = engine.join(rel);
            Self::wrapper(&path, fixture, prologue);
            fs::write(path.with_file_name("fake.env"), &env).unwrap();
        }
        // programs a daemon finds on its search path, by name
        let bin = root.join("bin");
        fs::create_dir_all(&bin).unwrap();
        for (name, rel) in [
            ("Build.sh", "Engine/Build/BatchFiles/Linux/Build.sh"),
            ("RunUAT.sh", "Engine/Build/BatchFiles/RunUAT.sh"),
            ("UnrealEditor-Cmd", "Engine/Binaries/Linux/UnrealEditor-Cmd"),
        ] {
            symlink(engine.join(rel), bin.join(name)).unwrap();
        }
        fs::write(root.join("game.env"), &env).unwrap();
        Engine { dir, args_log }
    }

    /// The daemon starts a program through its descriptor, so a program cannot find its own
    /// directory from `$0`: the wrapper names its knob file by absolute path.
    fn wrapper(path: &Path, which: &str, prologue: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            path,
            format!(
                "#!/bin/sh\n. {}\n{prologue}\nexec {} \"$@\"\n",
                path.with_file_name("fake.env").display(),
                fixtures().join(which).display()
            ),
        )
        .unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn root(&self) -> PathBuf {
        self.dir.path().canonicalize().unwrap()
    }

    fn engine(&self) -> String {
        self.root().join("engine").display().to_string()
    }

    fn bin(&self) -> String {
        self.root().join("bin").display().to_string()
    }

    fn args_log(&self) -> String {
        fs::read_to_string(&self.args_log).unwrap_or_default()
    }

    /// A packaged game inside `project`, with the same knobs.
    fn game(&self, project: &Path) {
        let path = project.join("Game.sh");
        Self::wrapper(&path, "fake-packaged-game", "");
        fs::copy(self.root().join("game.env"), project.join("fake.env")).unwrap();
    }
}

fn setup() -> Env {
    Env::new(adapter())
}

fn project_file(env: &Env) {
    fs::write(env.project().join("SampleGame.uproject"), "{}").unwrap();
}

fn uat(env: &Env, engine: &Engine, extra: &[&str]) -> oxidepm_runtime_testkit::Run {
    let engine_dir = engine.engine();
    let mut args = vec![
        "unreal",
        "uat",
        "--engine",
        &engine_dir,
        "--project",
        "SampleGame.uproject",
    ];
    args.extend_from_slice(extra);
    env.cli(&args)
}

#[test]
fn the_unreal_command_runs_the_program_and_reports_the_result() {
    let env = setup();
    project_file(&env);
    let engine = Engine::new(Some(env.project().join("args.log")), "success", "", "");
    let run = uat(&env, &engine, &[]);
    assert_eq!(run.code, 0, "{}", run.all());
    assert!(run.stdout.contains("unreal uat: ok"), "{}", run.all());
    assert!(
        run.stdout
            .contains("AutomationTool exiting with ExitCode=0"),
        "{}",
        run.all()
    );
    let logs = env.project().join(".oxidepm/unreal/logs");
    let log = fs::read_dir(&logs)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| !p.to_string_lossy().ends_with("-engine.log"))
        .expect("a log of the run");
    assert!(fs::read_to_string(log)
        .unwrap()
        .contains("BUILD COMMAND STARTED"));
    let args = engine.args_log();
    assert!(
        args.contains("BuildCookRun") && args.contains("-SkipZenStore"),
        "{args}"
    );
}

#[test]
fn the_json_result_has_the_documented_fields() {
    let env = setup();
    project_file(&env);
    let engine = Engine::new(Some(env.project().join("args.log")), "success", "", "");
    let engine_dir = engine.engine();
    let run = env.cli(&[
        "--json",
        "unreal",
        "ubt",
        "--engine",
        &engine_dir,
        "--project",
        "SampleGame.uproject",
    ]);
    assert_eq!(run.code, 0, "{}", run.all());
    let value: Value = serde_json::from_str(&run.stdout)
        .unwrap_or_else(|_| panic!("the output is not JSON:\n{}", run.all()));
    let result = &value["result"];
    for key in [
        "ok",
        "exit_code",
        "wall_s",
        "log",
        "key_lines",
        "engine_version",
    ] {
        assert!(!result[key].is_null(), "{key} missing in {value}");
    }
    assert_eq!(result["ok"], true);
    assert_eq!(result["engine_version"], "5.5.1");
    let text = value.to_string();
    assert!(text.contains("5.5.1"), "{text}");
}

#[test]
fn a_failing_program_gives_a_failed_result_and_exit_code_one() {
    let env = setup();
    project_file(&env);
    let engine = Engine::new(
        Some(env.project().join("args.log")),
        "nonzero",
        "FAKE_EXIT_CODE=3\nexport FAKE_EXIT_CODE",
        "",
    );
    let run = uat(&env, &engine, &[]);
    assert_eq!(run.code, 1, "{}", run.all());
    assert!(
        run.stdout.contains("failed (exit code Some(3))"),
        "{}",
        run.all()
    );
    assert!(
        run.stdout.contains("Error_UnknownCookFailure")
            || run.stdout.contains("ERROR: Cook failed"),
        "{}",
        run.all()
    );
}

#[test]
fn a_conflicting_build_has_a_parsed_conflict_in_the_command_reply() {
    let project = tempfile::tempdir().unwrap();
    fs::write(project.path().join("SampleGame.uproject"), "{}").unwrap();
    let project_path = project.path().canonicalize().unwrap();
    let engine = Engine::new(
        Some(project_path.join("args.log")),
        "conflict",
        "",
        "echo 'Result: Succeeded'",
    );
    let version = env!("CARGO_PKG_VERSION");
    let mut child = Command::new(env!("CARGO_BIN_EXE_oxidepm-unreal"))
        .current_dir(&project_path)
        .env("OXIDEPM_ADAPTER_PROTOCOLS", "1")
        .env("OXIDEPM_HOME", &project_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let output = BufReader::new(child.stdout.take().unwrap());
    for request in [
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocols": [1],
                "host": { "name": "oxidepmd", "version": version },
                "adapter": { "name": "unreal", "version": version },
                "kind": "service",
                "grant": { "level": "read", "scope": "opted-in" },
                "paths": { "state": project_path },
                "limits": { "max_line": 262144, "max_in_flight": 32, "event_queue": 1024 }
            }
        }),
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "command.invoke",
            "params": {
                "verb": "unreal",
                "argv": ["ubt", "--engine", engine.engine(), "--project", "SampleGame.uproject", "--retries", "0"],
                "cwd": project_path,
                "actor": { "class": "local", "label": "test" }
            }
        }),
    ] {
        writeln!(input, "{request}").unwrap();
    }
    let reply = output
        .lines()
        .map(|line| serde_json::from_str::<Value>(&line.unwrap()).unwrap())
        .find(|frame| frame["id"] == 2);
    drop(input);
    assert!(child.wait().unwrap().success());
    let reply = reply.expect("command response");
    assert_eq!(reply["result"]["exit_code"], 1, "{reply}");
    let result = &reply["result"]["result"];
    assert_eq!(result["ok"], false);
    assert_eq!(result["exit_code"], 10);
    assert_eq!(result["fail_kind"], "conflict");
    assert_eq!(result["attempts"].as_array().unwrap().len(), 1);
    assert_eq!(result["parsed"]["conflicting_instance"], true);
    assert_eq!(result["parsed"]["result_code"], "succeeded");
    assert_eq!(
        result["parsed"]["mutex_hash"],
        "0123456789abcdef0123456789abcdef01234567"
    );
}

#[test]
fn a_program_that_hangs_is_stopped_at_the_time_limit() {
    let env = setup();
    project_file(&env);
    let engine = Engine::new(Some(env.project().join("args.log")), "hang", "", "");
    let started = std::time::Instant::now();
    let run = uat(&env, &engine, &["--timeout", "2"]);
    assert_eq!(run.code, 1, "{}", run.all());
    assert!(
        run.stdout.contains("stopped at the time limit"),
        "{}",
        run.all()
    );
    assert!(started.elapsed().as_secs() < 60);
}

#[test]
fn a_dry_run_shows_the_command_and_starts_nothing() {
    let env = setup();
    project_file(&env);
    let engine = Engine::new(Some(env.project().join("args.log")), "success", "", "");
    let run = uat(&env, &engine, &["--dry-run"]);
    assert_eq!(run.code, 0, "{}", run.all());
    assert!(
        run.all().contains("RunUAT.sh") || run.all().contains("dry run"),
        "{}",
        run.all()
    );
    assert!(engine.args_log().is_empty());
    assert!(!env.project().join(".oxidepm").exists());
}

#[test]
fn a_request_outside_the_project_directory_is_refused() {
    let env = setup();
    project_file(&env);
    let engine = Engine::new(Some(env.project().join("args.log")), "success", "", "");
    let engine_dir = engine.engine();
    let run = env.cli(&[
        "unreal",
        "uat",
        "--engine",
        &engine_dir,
        "--project",
        "../elsewhere.uproject",
    ]);
    assert_eq!(run.code, 2, "{}", run.all());
    assert!(run.all().contains(".."), "{}", run.all());
    let run = env.cli(&["unreal", "wine"]);
    assert_eq!(run.code, 2, "{}", run.all());
    assert!(engine.args_log().is_empty());
}

#[test]
fn the_engine_program_cannot_write_outside_the_project_directory() {
    let env = setup();
    let sandbox = env.rpc(json!({ "type": "daemon_status" }));
    let abi = sandbox["sandbox"]["landlock_abi"].as_u64().unwrap_or(0);
    if abi == 0 {
        eprintln!("skipped: this kernel has no Landlock");
        return;
    }
    project_file(&env);
    let outside =
        tempfile::tempdir_in(std::env::var_os("TMPDIR").unwrap_or_else(|| "/var/tmp".into()))
            .unwrap();
    let target = outside.path().canonicalize().unwrap().join("escaped.txt");
    let inside = env.project().join("inside.txt");
    let prologue = format!(
        "echo x > {} 2>/dev/null; echo x > {} 2>/dev/null",
        target.display(),
        inside.display()
    );
    let engine = Engine::new(
        Some(env.project().join("args.log")),
        "success",
        "",
        &prologue,
    );
    let run = uat(&env, &engine, &[]);
    assert_eq!(run.code, 0, "{}", run.all());
    assert!(inside.exists(), "the project directory is writable");
    assert!(
        !target.exists(),
        "a write outside the project directory was allowed"
    );
}

/// Start an app of the unreal runtime. The app's own `PATH` has the fake engine's programs and the
/// system's, because the fixtures are shell scripts.
fn start_app(
    env: &Env,
    engine: &Engine,
    name: &str,
    command: &str,
    cwd: &Path,
    options: Value,
) -> Value {
    let runtime: oxidepm_core::Runtime = "unreal".parse().expect("a runtime name");
    let mut spec =
        oxidepm_core::AppSpec::new(name.into(), runtime, command.into(), cwd.to_path_buf());
    spec.restart_policy.auto_restart = false;
    spec.env.insert(
        "PATH".to_string(),
        format!("{}:/usr/bin:/bin", engine.bin()),
    );
    spec.adapters.insert("unreal".to_string(), options);
    env.rpc(json!({ "type": "start", "spec": spec }))
}

fn runtime_env(engine: &Engine) -> Env {
    let path = format!("{}:/usr/bin:/bin", engine.bin());
    let mut env = Env::bare(&[("PATH", &path)]);
    env.install(adapter());
    env
}

#[test]
fn the_runtime_has_the_daemon_run_the_engine_program_with_the_baked_flags() {
    let engine = Engine::new(None, "success", "", "");
    let env = runtime_env(&engine);
    project_file(&env);
    let reply = start_app(
        &env,
        &engine,
        "cook",
        "SampleGame.uproject",
        &env.project(),
        json!({"engine_version": "5.5"}),
    );
    assert_eq!(reply["type"], "started", "{reply}");
    assert!(
        wait_for(60, || env
            .app_log("cook", "out")
            .contains("AutomationTool exiting with ExitCode=0")),
        "{}\n{}",
        env.app_log("cook", "out"),
        env.daemon_stderr()
    );
    let args = engine.args_log();
    assert!(
        args.contains("BuildCookRun") && args.contains("-SkipZenStore"),
        "{args}"
    );
    assert!(args.contains("-LocalDataCachePath="), "{args}");
}

#[test]
fn the_runtime_builds_first_and_then_starts_a_packaged_game() {
    let engine = Engine::new(None, "success", "", "");
    let env = runtime_env(&engine);
    project_file(&env);
    engine.game(&env.project());
    let options =
        json!({"build": "uat", "project": "SampleGame.uproject", "engine_version": "5.5"});
    let reply = start_app(&env, &engine, "game", "Game.sh", &env.project(), options);
    assert_eq!(reply["type"], "started", "{reply}");
    assert!(
        wait_for(60, || env
            .app_log("game", "out")
            .contains("FIXTURE_MARKER: PASS")),
        "{}\n{:?}\n{}\n{}",
        env.app_log("game", "out"),
        env.app("game"),
        engine.args_log(),
        env.daemon_stderr()
    );
    let args = engine.args_log();
    let build = args.find("fake-uat").expect("the build ran");
    let game = args.find("fake-packaged-game").expect("the game ran");
    assert!(build < game, "{args}");
}

#[test]
fn the_runtime_refuses_a_game_without_a_build() {
    let engine = Engine::new(None, "success", "", "");
    let env = runtime_env(&engine);
    project_file(&env);
    engine.game(&env.project());
    let reply = start_app(&env, &engine, "game", "Game.sh", &env.project(), json!({}));
    assert_ne!(reply["type"], "started", "{reply}");
    assert!(reply.to_string().contains("build"), "{reply}");
    assert!(engine.args_log().is_empty());
}

#[test]
fn manifest_requires_network_and_fs_write_enforcement() {
    let manifest: Value =
        serde_json::from_str(&adapter().manifest).expect("valid unreal manifest JSON");
    let required: Vec<&str> = manifest["permissions"]["requires_enforcement"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(required.contains(&"network"), "{required:?}");
    assert!(required.contains(&"fs_write"), "{required:?}");
}
