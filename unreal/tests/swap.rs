//! Low-end packaging through the daemon with a temporary project and fake UAT.

use std::fs;
use std::io::Write;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::OnceLock;

use oxidepm_runtime_testkit::{core_bins, wait_for, Adapter, Env, Run};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

const TARGET: &str = "Config/DefaultEngine.ini";
const ORIGINAL: &[u8] = b"[Engine]\r\nQuality=original\r\n";
const LOW: &[u8] = b"[Engine]\nQuality=low\n";
const EDITED: &[u8] = b"[Engine]\nQuality=edited\n";

struct Fixture {
    env: Env,
    engine: tempfile::TempDir,
}

impl Fixture {
    fn new(script: &str) -> Self {
        static ADAPTER: OnceLock<Adapter> = OnceLock::new();
        let env = Env::new(ADAPTER.get_or_init(|| {
            Adapter::new(
                env!("CARGO_MANIFEST_DIR"),
                env!("CARGO_BIN_EXE_oxidepm-unreal"),
            )
        }));
        let project = env.project();
        fs::create_dir(project.join("Config")).unwrap();
        fs::write(project.join("SampleGame.uproject"), "{}").unwrap();
        fs::write(project.join(TARGET), ORIGINAL).unwrap();
        fs::set_permissions(project.join(TARGET), fs::Permissions::from_mode(0o640)).unwrap();
        fs::write(project.join("Low.ini"), LOW).unwrap();
        let engine = tempfile::tempdir().unwrap();
        let program = engine.path().join("Engine/Build/BatchFiles/RunUAT.sh");
        fs::create_dir_all(program.parent().unwrap()).unwrap();
        let fake = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-uat");
        fs::write(
            &program,
            format!(
                "#!/bin/sh\nset -eu\nsha256sum Config/DefaultEngine.ini >> .uat-hashes\n{script}\nexec '{}' \"$@\"\n",
                fake.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
        Self { env, engine }
    }

    fn commit(&self) {
        for args in [
            &["init"][..],
            &["add", "SampleGame.uproject", "Config", "Low.ini"],
            &["commit", "-m", "Add sample project"],
        ] {
            let output = Command::new("/usr/bin/git")
                .current_dir(self.env.project())
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .env("HOME", &self.env.home)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_AUTHOR_NAME", "Fixture")
                .env("GIT_AUTHOR_EMAIL", "fixture@example.test")
                .env("GIT_COMMITTER_NAME", "Fixture")
                .env("GIT_COMMITTER_EMAIL", "fixture@example.test")
                .args(args)
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
        }
    }

    fn args(&self, extra: &[&str]) -> Vec<String> {
        [
            "--json",
            "unreal-package",
            "build",
            "--engine",
            self.engine.path().to_str().unwrap(),
            "--project",
            "SampleGame.uproject",
        ]
        .into_iter()
        .chain(extra.iter().copied())
        .map(str::to_owned)
        .collect()
    }

    fn low_args(&self, extra: &[&str]) -> Vec<String> {
        self.args(&[&["--variant", "sm5-low", "--low-config", "Low.ini"], extra].concat())
    }

    fn cli(&self, args: &[String]) -> Run {
        self.env
            .cli(&args.iter().map(String::as_str).collect::<Vec<_>>())
    }

    fn low(&self, extra: &[&str], code: i32) -> Value {
        result(self.cli(&self.low_args(extra)), code)
    }

    fn journals(&self) -> PathBuf {
        oxidepm_core::Paths::new(&self.env.home)
            .adapter_state("unreal")
            .join("unreal/swaps")
    }

    fn backups(&self) -> PathBuf {
        self.env.project().join(".oxidepm/unreal/backup")
    }

    fn target(&self) -> PathBuf {
        self.env.project().join(TARGET)
    }

    fn spawn(&self, args: &[String]) -> Child {
        Command::new(&core_bins().cli)
            .env("HOME", &self.env.home)
            .env("OXIDEPM_HOME", &self.env.home)
            .current_dir(self.env.project())
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    }

    fn restored(&self) {
        assert_eq!(fs::read(self.target()).unwrap(), ORIGINAL);
        assert_eq!(
            fs::metadata(self.target()).unwrap().permissions().mode() & 0o7777,
            0o640
        );
        for dir in [self.journals(), self.backups()] {
            assert!(
                fs::read_dir(&dir).map_or_else(
                    |err| err.kind() == std::io::ErrorKind::NotFound,
                    |mut entries| entries.next().is_none()
                ),
                "unexpected entries in {dir:?}"
            );
        }
    }

    fn seed_journal(&self, project: &Path, id: &str, live: bool) -> (PathBuf, PathBuf) {
        let target = project.join(TARGET);
        let backup_dir = project.join(".oxidepm/unreal/backup").join(id);
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(&target, LOW).unwrap();
        fs::create_dir_all(&backup_dir).unwrap();
        let backup = backup_dir.join("original.ini");
        fs::write(&backup, ORIGINAL).unwrap();
        fs::set_permissions(&backup, fs::Permissions::from_mode(0o600)).unwrap();

        let state = self.env.adapter_state_dir("unreal");
        for dir in [state.join("unreal"), self.journals()] {
            if !dir.exists() {
                fs::create_dir(&dir).unwrap();
            }
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let stat = fs::read_to_string("/proc/self/stat").unwrap();
        let start: u64 = stat
            .rsplit_once(") ")
            .unwrap()
            .1
            .split_whitespace()
            .nth(19)
            .unwrap()
            .parse()
            .unwrap();
        let journal = self.journals().join(format!("{id}.json"));
        fs::write(
            &journal,
            serde_json::to_vec(&json!({
                "schema": 1,
                "swap_id": id,
                "project_dir": project,
                "target": target,
                "backup": backup,
                "original_sha256": hash(ORIGINAL),
                "low_sha256": hash(LOW),
                "mode": 0o640,
                "pid": std::process::id(),
                "pid_start_ticks": if live { start } else { start + 1 },
                "state": "swapped",
                "started_ms": 1_700_000_000_000_i64,
            }))
            .unwrap(),
        )
        .unwrap();
        fs::set_permissions(&journal, fs::Permissions::from_mode(0o600)).unwrap();
        if !live {
            // The recorded owner exited even though another process now has its PID.
            let owner = journal.with_extension("owner");
            fs::write(&owner, []).unwrap();
            fs::set_permissions(owner, fs::Permissions::from_mode(0o600)).unwrap();
        }
        (journal, backup)
    }
}

fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn result(run: Run, code: i32) -> Value {
    assert_eq!(run.code, code, "{}", run.all());
    let reply: Value =
        serde_json::from_str(&run.stdout).unwrap_or_else(|_| panic!("{}", run.all()));
    assert!(reply["result"].is_object(), "{reply}");
    reply["result"].clone()
}

#[test]
fn low_config_is_used_in_every_phase_and_the_archive_records_its_hash() {
    let fixture = Fixture::new("");
    fixture.commit();
    let reply = fixture.low(&[], 0);
    assert_eq!(reply["swap"]["restored"], true);
    assert_eq!(reply["swap"]["blocked"], false);
    assert_eq!(reply["swap"]["original_sha256"], hash(ORIGINAL));
    let phases = fs::read_to_string(fixture.env.project().join(".uat-hashes")).unwrap();
    let low_hash = hash(LOW);
    assert_eq!(
        phases.lines().collect::<Vec<_>>(),
        vec![format!("{low_hash}  {TARGET}"); 3]
    );
    let archive = reply["archive_dir"].as_str().unwrap();
    assert!(archive.ends_with("-sm5low"), "{archive}");
    let path = reply["manifest"].as_str().unwrap();
    let manifest: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    assert_eq!(manifest["variant"], "sm5-low");
    assert_eq!(manifest["swap_restored"], true);
    assert_eq!(manifest["low_sha256"], low_hash);
    assert_eq!(manifest["original_sha256"], hash(ORIGINAL));
    fixture.restored();
}

#[test]
fn a_failed_cook_restores_the_original_config() {
    let fixture = Fixture::new(
        r#"for arg in "$@"; do [ "$arg" != -cook ] || export FAKE_MODE=nonzero; done"#,
    );
    let reply = fixture.low(&[], 1);
    assert_eq!(reply["phases"][1]["status"], "failed");
    assert_eq!(reply["swap"]["restored"], true);
    fixture.restored();
}

#[test]
fn an_edit_during_packaging_is_preserved_and_reported() {
    let fixture = Fixture::new(
        r#"for arg in "$@"; do
            if [ "$arg" = -stage ]; then
                touch .package-ready
                while [ ! -f .package-continue ]; do sleep 0.05; done
            fi
        done"#,
    );
    let project = fixture.env.project();
    let child = fixture.spawn(&fixture.low_args(&["--budget", "15"]));
    let ready = wait_for(8, || project.join(".package-ready").is_file());
    if ready {
        fs::write(fixture.target(), EDITED).unwrap();
    }
    fs::write(project.join(".package-continue"), "").unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(ready, "fake UAT never reached staging: {output:?}");
    let run = Run {
        code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8(output.stdout).unwrap(),
        stderr: String::from_utf8(output.stderr).unwrap(),
    };
    let detail = run.all();
    let reply = result(run, 1);
    assert_eq!(reply["ok"], false);
    assert_eq!(reply["fail_kind"], "restore_blocked");
    assert_eq!(reply["swap"]["restored"], false);
    assert_eq!(reply["swap"]["blocked"], true);
    let id = reply["swap"]["id"].as_str().unwrap();
    let backup = fixture.backups().join(id).join("original.ini");
    assert_eq!(fs::read(&backup).unwrap(), ORIGINAL);
    assert!(fixture.journals().join(format!("{id}.json")).is_file());
    assert_eq!(fs::read(fixture.target()).unwrap(), EDITED);
    assert!(detail.contains(&hash(EDITED)), "{detail}");
    assert!(detail.contains(&hash(ORIGINAL)), "{detail}");
    assert!(detail.contains(backup.to_str().unwrap()), "{detail}");
    assert!(
        detail.contains(fixture.target().to_str().unwrap()),
        "{detail}"
    );
    let manifest: Value =
        serde_json::from_slice(&fs::read(reply["manifest"].as_str().unwrap()).unwrap()).unwrap();
    assert_eq!(manifest["swap_restored"], false);
}

#[test]
fn invalid_swap_paths_are_refused_before_the_package_writes() {
    let fixture = Fixture::new("");
    let project = fixture.env.project();
    let outside = tempfile::tempdir().unwrap();
    let external = outside.path().join("External.ini");
    fs::write(&external, "external").unwrap();
    symlink(&external, project.join("Linked.ini")).unwrap();
    symlink("DefaultEngine.ini", project.join("Config/Linked.ini")).unwrap();
    fs::hard_link(fixture.target(), project.join("Same.ini")).unwrap();
    fs::write(project.join("Config/Wrong.txt"), LOW).unwrap();
    for (args, message) in [
        (vec!["--low-config", "../Low.ini"], ".."),
        (vec!["--low-config", "Linked.ini"], "outside"),
        (vec!["--low-config", TARGET], "same file"),
        (vec!["--low-config", "Same.ini"], "same file"),
        (
            vec!["--low-config", "Low.ini", "--swap-target", "Low.ini"],
            "Config",
        ),
        (
            vec![
                "--low-config",
                "Low.ini",
                "--swap-target",
                "Config/Wrong.txt",
            ],
            ".ini",
        ),
        (
            vec![
                "--low-config",
                "Low.ini",
                "--swap-target",
                "Config/Linked.ini",
            ],
            "symbolic link",
        ),
    ] {
        let args = fixture.args(&[&["--variant", "sm5-low"], &args[..]].concat());
        let reply = result(fixture.cli(&args), 2);
        assert!(
            reply["error"].as_str().unwrap().contains(message),
            "{reply}"
        );
    }
    assert_eq!(fs::read(&external).unwrap(), b"external");
    assert!(!project.join(".oxidepm").exists());
    assert!(!project.join(".uat-hashes").exists());
    assert!(!fixture.journals().exists());
    fixture.restored();
}

#[test]
fn a_dry_run_does_not_start_or_write_a_swap() {
    let fixture = Fixture::new("");
    let mut args = fixture.low_args(&[]);
    args.insert(1, "--dry-run".into());
    let reply = result(fixture.cli(&args), 0);
    assert_eq!(reply["dry_run"], true);
    assert!(!fixture.env.project().join(".oxidepm").exists());
    assert!(!fixture.env.project().join(".uat-hashes").exists());
    assert!(!fixture.journals().exists());
    fixture.restored();
}

#[test]
fn recovery_skips_live_and_outside_projects_and_previews_without_writing() {
    let fixture = Fixture::new("");
    let project = fixture.env.project();
    let outside = tempfile::tempdir().unwrap();
    let (outside_journal, outside_backup) =
        fixture.seed_journal(outside.path(), "swap-1700000000000-fedcba", false);
    let id = "swap-1700000000000-abcdef";
    let (live_journal, live_backup) = fixture.seed_journal(&project, id, true);
    let run = fixture.env.cli(&["--json", "unreal-package", "recover"]);
    assert!(
        run.all().contains("recover needs to run from"),
        "{}",
        run.all()
    );
    result(run, 0);
    assert!(outside_journal.is_file() && outside_backup.is_file());
    assert!(live_journal.is_file() && live_backup.is_file());
    assert_eq!(fs::read(outside.path().join(TARGET)).unwrap(), LOW);
    assert_eq!(fs::read(fixture.target()).unwrap(), LOW);

    let (journal, backup) = fixture.seed_journal(&project, id, false);
    let before = fs::read(&journal).unwrap();
    let reply = result(
        fixture
            .env
            .cli(&["--json", "--dry-run", "unreal-package", "recover"]),
        0,
    );
    assert_eq!(reply["dry_run"], true);
    assert!(reply["swaps"]
        .as_array()
        .unwrap()
        .iter()
        .any(|entry| entry["id"] == id && entry["status"] == "would_restore"));
    assert_eq!(fs::read(journal).unwrap(), before);
    assert_eq!(fs::read(backup).unwrap(), ORIGINAL);
    assert_eq!(fs::read(fixture.target()).unwrap(), LOW);
}

#[test]
fn recovery_preserves_a_corrupted_backup() {
    let fixture = Fixture::new("");
    let (journal, backup) =
        fixture.seed_journal(&fixture.env.project(), "swap-1700000000000-abcdef", false);
    fs::write(&backup, "corrupted").unwrap();
    let run = fixture.env.cli(&["--json", "unreal-package", "recover"]);
    assert!(run.all().contains("backup"), "{}", run.all());
    let reply = result(run, 1);
    assert_eq!(reply["ok"], false);
    assert_eq!(reply["swaps"][0]["status"], "blocked");
    assert_eq!(fs::read(fixture.target()).unwrap(), LOW);
    assert_eq!(fs::read(backup).unwrap(), b"corrupted");
    assert!(journal.exists());
}

#[test]
fn a_killed_adapter_is_recovered_before_the_next_package_phase() {
    let fixture = Fixture::new(
        r#"if [ -f hold ]; then
            echo "$$" > .uat-pid
            while [ -f hold ]; do sleep 0.05; done
        fi"#,
    );
    let project = fixture.env.project();
    let hold = project.join("hold");
    fs::write(&hold, "").unwrap();
    let before = fixture.env.adapter_pids();
    let child = fixture.spawn(&fixture.low_args(&["--phase", "build", "--budget", "15"]));
    let ready = wait_for(8, || project.join(".uat-pid").is_file());
    let candidates: Vec<_> = fixture
        .env
        .adapter_pids()
        .into_iter()
        .filter(|pid| !before.contains(pid))
        .collect();
    if !ready || candidates.len() != 1 {
        fs::remove_file(&hold).unwrap();
        let output = child.wait_with_output().unwrap();
        panic!("fake UAT not ready or adapter PID ambiguous: {candidates:?}, {output:?}");
    }
    let pid = candidates[0];
    let installed = fs::read(fixture.target()).unwrap();
    // SAFETY: this is the relayed adapter started for this fixture's invocation.
    let killed = unsafe { libc::kill(pid, libc::SIGKILL) };
    fs::remove_file(&hold).unwrap();
    let output = child.wait_with_output().unwrap();
    assert_eq!(killed, 0);
    assert_eq!(installed, LOW);
    assert!(!output.status.success(), "{output:?}");
    assert!(fixture.journals().read_dir().unwrap().next().is_some());
    assert!(fixture.backups().read_dir().unwrap().next().is_some());
    assert_eq!(fs::read(fixture.target()).unwrap(), LOW);

    let reply = result(fixture.cli(&fixture.args(&["--phase", "build"])), 0);
    assert_eq!(reply["phases"][0]["status"], "done");
    let phases = fs::read_to_string(project.join(".uat-hashes")).unwrap();
    assert_eq!(
        phases.lines().last().unwrap(),
        format!("{}  {TARGET}", hash(ORIGINAL))
    );
    fixture.restored();
}

#[test]
fn an_oversized_or_nonregular_config_is_refused() {
    let fixture = Fixture::new("");
    let project = fixture.env.project();
    let low = project.join("Low.ini");
    fs::File::options()
        .write(true)
        .open(&low)
        .unwrap()
        .set_len(4 * 1024 * 1024 + 1)
        .unwrap();
    let reply = fixture.low(&[], 2);
    assert!(
        reply["error"].as_str().unwrap().contains("4 MiB"),
        "{reply}"
    );

    fs::remove_file(&low).unwrap();
    fs::create_dir(&low).unwrap();
    let reply = fixture.low(&[], 2);
    assert!(
        reply["error"].as_str().unwrap().contains("regular file"),
        "{reply}"
    );
    assert!(!project.join(".oxidepm").exists());
    fixture.restored();
}

#[test]
fn an_unwritable_config_directory_is_reported_before_starting_a_package() {
    let fixture = Fixture::new("");
    let config = fixture.env.project().join("Config");
    fs::set_permissions(&config, fs::Permissions::from_mode(0o555)).unwrap();
    let run = fixture.cli(&fixture.low_args(&[]));
    fs::set_permissions(&config, fs::Permissions::from_mode(0o755)).unwrap();
    let reply = result(run, 2);
    assert!(
        reply["error"]
            .as_str()
            .unwrap()
            .contains(config.to_str().unwrap()),
        "{reply}"
    );
    assert!(!fixture.env.project().join(".oxidepm").exists());
    fixture.restored();
}

#[test]
fn a_cook_timeout_restores_the_config_before_returning() {
    let fixture = Fixture::new("export FAKE_MODE=hang");
    let reply = fixture.low(&["--phase", "cook", "--budget", "3"], 0);
    assert_eq!(reply["phases"][1]["status"], "phase_timeout");
    assert_eq!(reply["swap"]["restored"], true);
    fixture.restored();
}

#[test]
fn a_partial_low_run_can_resume_with_the_same_config() {
    let fixture = Fixture::new("");
    fixture.commit();
    let reply = fixture.low(&["--phase", "cook"], 0);
    let id = reply["id"].as_str().unwrap();
    let low = fixture.env.project().join("Low.ini");
    fixture.restored();
    fs::write(&low, EDITED).unwrap();
    let args = ["--json", "unreal-package", "build", "--resume", id];
    let refused = result(fixture.env.cli(&args), 2);
    assert!(
        refused["error"].as_str().unwrap().contains("changed"),
        "{refused}"
    );
    fs::write(low, LOW).unwrap();
    let complete = result(fixture.env.cli(&args), 0);
    assert_eq!(complete["phases"][2]["status"], "done");
    assert_eq!(complete["swap"]["restored"], true);
    fixture.restored();
}

#[test]
fn shutdown_stops_uat_before_restoring_the_config() {
    let fixture = Fixture::new(
        r#"echo "$$" > .uat-pid
           export FAKE_MODE=hang"#,
    );
    let project = fixture.env.project();
    let version = env!("CARGO_PKG_VERSION");
    let mut child = Command::new(env!("CARGO_BIN_EXE_oxidepm-unreal"))
        .env("HOME", &fixture.env.home)
        .env("OXIDEPM_HOME", &fixture.env.home)
        .env("OXIDEPM_ADAPTER_PROTOCOLS", "1")
        .current_dir(&project)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let argv = fixture.low_args(&["--phase", "cook", "--budget", "15"]);
    for request in [
        json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {
                "protocols": [1],
                "host": { "name": "oxidepmd", "version": version },
                "adapter": { "name": "unreal", "version": version },
                "kind": "tool",
                "grant": { "level": "read", "scope": "all" },
                "paths": { "state": fixture.env.adapter_state_dir("unreal") },
                "limits": { "max_line": 262144, "max_in_flight": 32, "event_queue": 1024 }
            }
        }),
        json!({
            "jsonrpc": "2.0", "id": 2, "method": "command.invoke",
            "params": {
                "verb": "unreal-package", "argv": &argv[2..], "cwd": project,
                "actor": { "class": "local", "label": "test" }
            }
        }),
    ] {
        writeln!(input, "{request}").unwrap();
    }
    let pid_file = project.join(".uat-pid");
    let ready = wait_for(8, || {
        fs::read_to_string(&pid_file).is_ok_and(|pid| pid.trim().parse::<u32>().is_ok())
    });
    let installed = fs::read(fixture.target()).unwrap();
    writeln!(
        input,
        "{}",
        json!({ "jsonrpc": "2.0", "id": 3, "method": "shutdown", "params": {} })
    )
    .unwrap();
    drop(input);
    let output = child.wait_with_output().unwrap();
    assert!(ready && output.status.success(), "{output:?}");
    assert_eq!(installed, LOW);
    let pid = fs::read_to_string(pid_file).unwrap();
    assert!(
        !Path::new("/proc").join(pid.trim()).exists(),
        "UAT survived shutdown"
    );
    fixture.restored();
}

#[test]
fn a_nested_project_can_use_a_custom_ini_under_its_config_directory() {
    let fixture = Fixture::new("sha256sum Game/Config/Actual/Custom.ini >> .custom-hashes");
    let cwd = fixture.env.project();
    let project = cwd.join("Game");
    fs::create_dir_all(project.join("Config/Actual")).unwrap();
    fs::write(project.join("SampleGame.uproject"), "{}").unwrap();
    fs::write(project.join("Low.ini"), LOW).unwrap();
    let target = project.join("Config/Actual/Custom.ini");
    fs::write(&target, ORIGINAL).unwrap();
    symlink("Actual", project.join("Config/Internal")).unwrap();

    let mut args = fixture.args(&[
        "--variant",
        "sm5-low",
        "--low-config",
        "Game/Low.ini",
        "--swap-target",
        "Config/Internal/Custom.ini",
        "--phase",
        "build",
    ]);
    args[6] = "Game/SampleGame.uproject".into();
    let reply = result(fixture.cli(&args), 0);
    assert_eq!(reply["swap"]["restored"], true);
    assert!(fs::read_to_string(cwd.join(".custom-hashes"))
        .unwrap()
        .starts_with(&hash(LOW)));
    assert_eq!(fs::read(target).unwrap(), ORIGINAL);
    assert!(project
        .join(".oxidepm/unreal/backup")
        .read_dir()
        .unwrap()
        .next()
        .is_none());
    fixture.restored();
}

#[test]
fn a_world_writable_target_is_refused_before_the_swap() {
    let fixture = Fixture::new("");
    let target = fixture.target();
    fs::set_permissions(&target, fs::Permissions::from_mode(0o666)).unwrap();
    let run = fixture.cli(&fixture.low_args(&[]));
    let mode = fs::metadata(&target).unwrap().permissions().mode() & 0o7777;
    let reply = result(run, 2);
    assert!(
        reply["error"].as_str().unwrap().contains("world write"),
        "{reply}"
    );
    assert_eq!(mode, 0o666);
    assert_eq!(fs::read(&target).unwrap(), ORIGINAL);
    fs::set_permissions(target, fs::Permissions::from_mode(0o640)).unwrap();
    assert!(!fixture.env.project().join(".oxidepm").exists());
    fixture.restored();
}

#[test]
fn readonly_subcommands_do_not_run_swap_recovery() {
    let fixture = Fixture::new("");
    let project = fixture.env.project();
    let (journal, _backup) = fixture.seed_journal(&project, "swap-1700000000000-abcdef", false);
    assert_eq!(fs::read(fixture.target()).unwrap(), LOW);

    // --help and -h must not run swap::recover or touch disk.
    for flag in ["--help", "-h"] {
        let run = fixture.env.cli(&["--json", "unreal-package", flag]);
        assert_eq!(run.code, 0, "{flag}: {}", run.all());
        assert!(
            journal.exists(),
            "{flag} must not recover or delete journal"
        );
        assert_eq!(
            fs::read(fixture.target()).unwrap(),
            LOW,
            "{flag} must not mutate target file"
        );
    }

    // status must not run swap::recover either.
    let status = fixture
        .env
        .cli(&["--json", "unreal-package", "status", "pkg-1-000001"]);
    assert_eq!(status.code, 2, "{}", status.all());
    assert!(
        journal.exists(),
        "status must not recover or delete journal"
    );
    assert_eq!(fs::read(fixture.target()).unwrap(), LOW);

    // validate and verify on a missing/minimal dir must not run swap::recover either.
    for verb in ["validate", "verify"] {
        let _ = fixture
            .env
            .cli(&["--json", "unreal-package", verb, "missing-archive"]);
        assert!(
            journal.exists(),
            "{verb} must not recover or delete journal"
        );
        assert_eq!(fs::read(fixture.target()).unwrap(), LOW);
    }

    // Even if the swaps directory has a malformed/broken journal, --help must still succeed.
    fs::write(fixture.journals().join("broken.json"), b"{not valid json").unwrap();
    let help = fixture.env.cli(&["--json", "unreal-package", "--help"]);
    assert_eq!(help.code, 0, "{}", help.all());
}
