//! Packaging through the daemon with a temporary project and fake AutomationTool.

use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;

use oxidepm_runtime_testkit::{core_bins, wait_for, Adapter, Env};
use serde_json::Value;
use sha2::{Digest, Sha256};

struct Fixture {
    env: Env,
    engine: PathBuf,
    _engine_dir: tempfile::TempDir,
}

impl Fixture {
    fn new(prologue: &str) -> Self {
        static ADAPTER: OnceLock<Adapter> = OnceLock::new();
        let env = Env::new(ADAPTER.get_or_init(|| {
            Adapter::new(
                env!("CARGO_MANIFEST_DIR"),
                env!("CARGO_BIN_EXE_oxidepm-unreal"),
            )
        }));
        fs::write(env.project().join("SampleGame.uproject"), "{}").unwrap();
        let engine_dir = tempfile::tempdir().unwrap();
        let engine = engine_dir.path().canonicalize().unwrap();
        let program = engine.join("Engine/Build/BatchFiles/RunUAT.sh");
        fs::create_dir_all(program.parent().unwrap()).unwrap();
        fs::write(
            engine.join("Engine/Build/Build.version"),
            r#"{"MajorVersion": 5, "MinorVersion": 5, "PatchVersion": 1}"#,
        )
        .unwrap();
        let fake = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-uat");
        fs::write(
            &program,
            format!(
                "#!/bin/sh\nexport FAKE_ARGS_LOG=\"$PWD/.uat-argv\"\n{prologue}\nexec '{}' \"$@\"\n",
                fake.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
        Self {
            env,
            engine,
            _engine_dir: engine_dir,
        }
    }

    fn build(&self, extra: &[&str]) -> Vec<String> {
        [
            "--json",
            "unreal-package",
            "build",
            "--engine",
            self.engine.to_str().unwrap(),
            "--project",
            "SampleGame.uproject",
        ]
        .into_iter()
        .chain(extra.iter().copied())
        .map(str::to_owned)
        .collect()
    }

    fn run(&self, args: &[&str], code: i32) -> Value {
        let run = self.env.cli(args);
        assert_eq!(run.code, code, "{}", run.all());
        let value: Value = serde_json::from_str(&run.stdout)
            .unwrap_or_else(|_| panic!("expected a JSON reply:\n{}", run.all()));
        assert!(value["result"].is_object(), "{value}");
        value["result"].clone()
    }

    fn run_build(&self, extra: &[&str], code: i32) -> Value {
        let args = self.build(extra);
        self.run(&args.iter().map(String::as_str).collect::<Vec<_>>(), code)
    }

    fn status(&self, id: &str) -> Value {
        self.run(&["--json", "unreal-package", "status", id], 0)
    }

    fn argv(&self) -> Vec<Vec<String>> {
        fs::read_to_string(self.env.project().join(".uat-argv"))
            .unwrap_or_default()
            .lines()
            .map(|line| line.split('\t').skip(1).map(str::to_owned).collect())
            .collect()
    }

    fn git(&self, args: &[&str]) -> String {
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
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    fn commit(&self) -> String {
        fs::write(
            self.env.project().join(".gitignore"),
            ".oxidepm/\n.uat-argv\n",
        )
        .unwrap();
        self.git(&["init"]);
        self.git(&["add", ".gitignore", "SampleGame.uproject"]);
        self.git(&["commit", "-m", "Add sample project"]);
        self.git(&["rev-parse", "HEAD"])
    }

    fn packages(&self) -> PathBuf {
        oxidepm_core::Paths::new(&self.env.home)
            .adapter_state("unreal")
            .join("unreal/packages")
    }
}

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key]
        .as_str()
        .unwrap_or_else(|| panic!("{key}: {value}"))
}

fn statuses(value: &Value) -> Vec<&str> {
    value["phases"]
        .as_array()
        .unwrap()
        .iter()
        .map(|phase| text(phase, "status"))
        .collect()
}

#[test]
fn all_phases_archive_the_project_and_record_the_revision() {
    let fixture = Fixture::new("");
    let commit = fixture.commit();
    let result = fixture.run_build(
        &[
            "--phase",
            "all",
            "--archive-root",
            "archives with spaces",
            "--config",
            "Shipping",
        ],
        0,
    );
    assert_eq!(statuses(&result), ["done", "done", "done", "done"]);
    assert_eq!(result["ok"], true);
    assert_eq!(result["paused"], false);
    assert!(result["next_phase"].is_null());
    let archive = Path::new(text(&result, "archive_dir"));
    assert_eq!(
        archive.parent().unwrap(),
        fixture.env.project().join("archives with spaces")
    );
    let name = archive.file_name().unwrap().to_str().unwrap();
    let parts: Vec<_> = name.split('-').collect();
    assert_eq!(parts.iter().map(|p| p.len()).collect::<Vec<_>>(), [8, 6, 8]);
    assert!(parts[..2]
        .iter()
        .all(|p| p.bytes().all(|b| b.is_ascii_digit())));
    assert_eq!(parts[2], &commit[..8]);
    assert!(archive
        .join("Linux/SampleGame/Content/Paks/SampleGame-Linux.pak")
        .is_file());

    let manifest_path = Path::new(text(&result, "manifest"));
    assert_eq!(manifest_path, archive.join("package-manifest.json"));
    assert_eq!(
        fs::metadata(manifest_path).unwrap().permissions().mode() & 0o777,
        0o644
    );
    let bytes = fs::read(manifest_path).unwrap();
    let manifest: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(manifest["version"], 1);
    assert_eq!(manifest["schema"], "unreal-package");
    assert_eq!(manifest["id"], result["id"]);
    assert_eq!(manifest["commit"], commit);
    assert_eq!(manifest["dirty"], false);
    assert_eq!(manifest["engine_version"], "5.5.1");
    assert_eq!(manifest["variant"], "normal");
    assert_eq!(manifest["platform"], "Linux");
    assert_eq!(manifest["config"], "Shipping");
    assert_eq!(manifest["flags"]["row"], "5.5");
    assert!(manifest["flags"]["warnings"][0]
        .as_str()
        .unwrap()
        .contains("real engine"));
    assert!(manifest["ended_ms"].as_u64().unwrap() >= manifest["created_ms"].as_u64().unwrap());
    let argv = fixture.argv();
    assert_eq!(argv.len(), 3);
    let extra = [
        vec!["-build".to_owned(), "-skipcook".into(), "-skipstage".into()],
        vec!["-skipbuild".into(), "-cook".into(), "-skipstage".into()],
        vec![
            "-skipbuild".into(),
            "-skipcook".into(),
            "-stage".into(),
            "-pak".into(),
            "-archive".into(),
            format!("-archivedirectory={}", archive.display()),
        ],
    ];
    for (index, (name, seen)) in ["build", "cook", "package"]
        .into_iter()
        .zip(argv)
        .enumerate()
    {
        let phase = &manifest["phases"][index];
        assert_eq!(phase["name"], name);
        assert_eq!(phase["exit_code"], 0);
        let recorded = phase["argv"].as_array().unwrap();
        assert!(recorded[0].as_str().unwrap().ends_with("RunUAT.sh"));
        assert_eq!(
            seen,
            recorded[1..]
                .iter()
                .map(|arg| arg.as_str().unwrap())
                .collect::<Vec<_>>()
        );
        assert!(seen.contains(&"-SkipZenStore".into()));
        assert!(seen.ends_with(&extra[index]));
    }
    let evidence = &result["evidence"];
    assert_eq!(evidence["kind"], "manifest");
    assert_eq!(evidence["ref"], result["manifest"]);
    assert_eq!(evidence["checksum"], format!("{:x}", Sha256::digest(bytes)));
}

#[test]
fn a_cooked_run_can_resume_at_package_and_the_manifest_is_immutable() {
    let fixture = Fixture::new("");
    fixture.commit();
    let result = fixture.run_build(&["--phase", "cook"], 0);
    let id = text(&result, "id");
    assert_eq!(statuses(&result), ["pending", "done", "pending", "pending"]);
    assert_eq!(result["next_phase"], "package");
    let state = fixture.packages().join(format!("{id}.json"));
    assert_eq!(
        fs::metadata(&state).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let mut saved: Value = serde_json::from_slice(&fs::read(&state).unwrap()).unwrap();
    saved["phases"].as_array_mut().unwrap().truncate(3);
    fs::write(&state, serde_json::to_vec(&saved).unwrap()).unwrap();
    let finished = fixture.run(
        &[
            "--json",
            "unreal-package",
            "build",
            "--resume",
            id,
            "--phase",
            "package",
        ],
        0,
    );
    assert_eq!(finished["archive_dir"], result["archive_dir"]);
    assert_eq!(statuses(&finished), ["pending", "done", "done", "done"]);
    assert_eq!(fixture.argv().len(), 2);
    let manifest = Path::new(text(&finished, "manifest"));
    let bytes = fs::read(manifest).unwrap();
    let modified = fs::metadata(manifest).unwrap().modified().unwrap();
    assert_eq!(fixture.status(id)["manifest"], finished["manifest"]);
    let refused = fixture.run(&["--json", "unreal-package", "build", "--resume", id], 2);
    assert!(text(&refused, "error").contains("finished"), "{refused}");
    assert_eq!(fs::read(manifest).unwrap(), bytes);
    assert_eq!(
        fs::metadata(manifest).unwrap().modified().unwrap(),
        modified
    );
    assert_eq!(fixture.argv().len(), 2);
}

#[test]
fn a_run_can_resume_validation_after_publishing_its_manifest() {
    let fixture = Fixture::new("");
    fixture.commit();
    let complete = fixture.run_build(&["--phase", "package"], 0);
    let id = text(&complete, "id");
    let path = fixture.packages().join(format!("{id}.json"));
    let mut saved: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    saved["finished"] = false.into();
    saved["next_phase"] = "validate".into();
    saved["phases"][3]["status"] = "running".into();
    fs::write(path, serde_json::to_vec(&saved).unwrap()).unwrap();

    let manifest = Path::new(text(&complete, "manifest"));
    let modified = fs::metadata(manifest).unwrap().modified().unwrap();
    let reply = fixture.run(&["--json", "unreal-package", "build", "--resume", id], 0);
    assert_eq!(reply["validation"], complete["validation"]);
    assert_eq!(reply["evidence"], complete["evidence"]);
    assert_eq!(
        fs::metadata(manifest).unwrap().modified().unwrap(),
        modified
    );
    assert_eq!(fixture.argv().len(), 1);
}

#[test]
fn a_failed_cook_stops_before_packaging() {
    let fixture = Fixture::new(
        r#"for arg in "$@"; do [ "$arg" != -cook ] || export FAKE_MODE=nonzero; done"#,
    );
    let result = fixture.run_build(&[], 1);
    assert_eq!(statuses(&result), ["done", "failed", "pending", "pending"]);
    assert_eq!(result["ok"], false);
    assert_eq!(result["paused"], false);
    assert_eq!(result["fail_kind"], "build");
    assert!(result["manifest"].is_null());
    assert_eq!(fixture.argv().len(), 2);
    assert!(!Path::new(text(&result, "archive_dir"))
        .join("Linux")
        .exists());
}

#[test]
fn an_empty_budget_pauses_without_starting_uat_and_resume_skips_done_phases() {
    let fixture = Fixture::new("");
    fixture.commit();
    let result = fixture.run_build(&["--budget", "0"], 0);
    assert_eq!(
        statuses(&result),
        ["pending", "pending", "pending", "pending"]
    );
    assert_eq!(result["paused"], true);
    assert_eq!(result["next_phase"], "build");
    assert!(fixture.argv().is_empty());
    let id = text(&result, "id");
    fixture.run(
        &[
            "--json",
            "unreal-package",
            "build",
            "--resume",
            id,
            "--phase",
            "build",
        ],
        0,
    );
    let result = fixture.run(&["--json", "unreal-package", "build", "--resume", id], 0);
    assert_eq!(statuses(&result), ["done", "done", "done", "done"]);
    assert_eq!(fixture.argv().len(), 3);
}

#[test]
fn a_cook_timeout_pauses_at_cook() {
    let fixture =
        Fixture::new(r#"for arg in "$@"; do [ "$arg" != -cook ] || export FAKE_MODE=hang; done"#);
    let result = fixture.run_build(&["--phase", "cook", "--budget", "3"], 0);
    assert_eq!(
        statuses(&result),
        ["pending", "phase_timeout", "pending", "pending"]
    );
    assert_eq!(result["paused"], true);
    assert_eq!(result["fail_kind"], "timeout");
    assert_eq!(result["next_phase"], "cook");
    let log = text(&result["phases"][1], "log");
    assert!(fs::read_to_string(log).unwrap().contains("FAKE_HANG_READY"));
}

#[test]
fn close_runs_get_distinct_archives_and_record_nogit() {
    let fixture = Fixture::new("");
    let first = fixture.run_build(&["--phase", "package"], 1);
    let second = fixture.run_build(&["--phase", "package"], 1);
    assert_ne!(first["id"], second["id"]);
    assert_ne!(first["archive_dir"], second["archive_dir"]);
    for result in [first, second] {
        assert_eq!(result["validation"]["verdict"], "PARTIAL PASS");
        let manifest: Value =
            serde_json::from_slice(&fs::read(text(&result, "manifest")).unwrap()).unwrap();
        assert_eq!(manifest["commit"], "nogit");
        assert_eq!(manifest["dirty"], false);
    }
}

#[test]
fn a_dirty_project_is_recorded() {
    let fixture = Fixture::new("");
    fixture.commit();
    fs::write(fixture.env.project().join("SampleGame.uproject"), "{ }").unwrap();
    let result = fixture.run_build(&["--phase", "package"], 0);
    let manifest: Value =
        serde_json::from_slice(&fs::read(text(&result, "manifest")).unwrap()).unwrap();
    assert_eq!(manifest["dirty"], true);
}

#[test]
fn package_paths_must_stay_inside_the_project_directory() {
    let fixture = Fixture::new("");
    let external = tempfile::tempdir().unwrap();
    let outside_project = external.path().join("Outside.uproject");
    let outside_archive = external.path().join("archive");
    fs::write(&outside_project, "{}").unwrap();
    symlink(
        &outside_project,
        fixture.env.project().join("Linked.uproject"),
    )
    .unwrap();
    symlink(external.path(), fixture.env.project().join("linked")).unwrap();
    for (arg, path) in [
        ("--project", outside_project.to_str().unwrap()),
        ("--project", "Linked.uproject"),
        ("--archive-root", outside_archive.to_str().unwrap()),
        ("--archive-root", "linked/archive"),
    ] {
        let args = [
            "--json",
            "unreal-package",
            "build",
            "--engine",
            fixture.engine.to_str().unwrap(),
        ];
        let result = if arg == "--project" {
            fixture.run(&[&args[..], &[arg, path]].concat(), 2)
        } else {
            fixture.run_build(&[arg, path], 2)
        };
        let error = text(&result, "error");
        assert!(
            error.contains("outside") || error.contains("symbolic link"),
            "{result}"
        );
    }
    assert!(!outside_archive.exists());
    assert!(fixture.argv().is_empty());
    assert!(!fixture.packages().exists());
}

#[test]
fn an_unknown_id_and_an_unknown_state_schema_are_refused() {
    let fixture = Fixture::new("");
    let unknown = fixture.run(
        &[
            "--json",
            "unreal-package",
            "build",
            "--resume",
            "pkg-1700000000000-abcdef",
        ],
        2,
    );
    assert!(
        text(&unknown, "error").contains("unknown package"),
        "{unknown}"
    );
    let result = fixture.run_build(&["--budget", "0"], 0);
    let id = text(&result, "id");
    let path = fixture.packages().join(format!("{id}.json"));
    let mut state: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    state["version"] = 99.into();
    fs::write(path, serde_json::to_vec(&state).unwrap()).unwrap();
    let refused = fixture.run(&["--json", "unreal-package", "status", id], 2);
    assert!(text(&refused, "error").contains("schema"), "{refused}");
}

#[test]
fn status_reads_a_running_phase_while_the_heavy_slot_is_held() {
    let fixture = Fixture::new("if [ -f hold ]; then while [ -f hold ]; do sleep 0.05; done; fi");
    let result = fixture.run_build(&["--budget", "0"], 0);
    let id = text(&result, "id");
    let hold = fixture.env.project().join("hold");
    fs::write(&hold, "").unwrap();
    let mut child = Command::new(&core_bins().cli)
        .env("HOME", &fixture.env.home)
        .env("OXIDEPM_HOME", &fixture.env.home)
        .current_dir(fixture.env.project())
        .args([
            "unreal-package",
            "build",
            "--resume",
            id,
            "--phase",
            "build",
            "--budget",
            "15",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let observed = wait_for(8, || {
        let result = fixture.status(id);
        let statuses = statuses(&result);
        statuses[0] == "running" && fixture.env.project().join(".oxidepm/unreal/logs").is_dir()
    });
    fs::remove_file(hold).unwrap();
    let code = child.wait().unwrap();
    assert!(observed, "never saw a running phase");
    assert!(code.success(), "{code}");
    assert_eq!(
        statuses(&fixture.status(id)),
        ["done", "pending", "pending", "pending"]
    );
}

#[test]
fn dry_run_prints_each_argv_and_creates_nothing() {
    let fixture = Fixture::new("");
    let mut args = fixture.build(&[]);
    args.insert(1, "--dry-run".into());
    let result = fixture.run(&args.iter().map(String::as_str).collect::<Vec<_>>(), 0);
    assert_eq!(result["dry_run"], true);
    assert_eq!(
        statuses(&result),
        ["pending", "pending", "pending", "pending"]
    );
    for (index, flag) in ["-build", "-cook", "-archive"].into_iter().enumerate() {
        let argv = result["phases"][index]["argv"].as_array().unwrap();
        assert_eq!(argv[1], "BuildCookRun");
        assert!(argv.iter().any(|arg| arg == flag));
    }
    assert!(!Path::new(text(&result, "archive_dir")).exists());
    assert!(!fixture.env.project().join(".oxidepm").exists());
    assert!(!fixture.packages().exists());
    assert!(fixture.argv().is_empty());
}

#[test]
fn the_low_variant_requires_a_config_file() {
    let fixture = Fixture::new("");
    let result = fixture.run_build(&["--variant", "sm5-low"], 2);
    assert!(text(&result, "error").contains("needs --low-config"));
    assert!(!fixture.packages().exists());
    assert!(fixture.argv().is_empty());
}
