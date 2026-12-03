//! Package validation through the daemon with temporary archives.

use std::ffi::CString;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

use oxidepm_runtime_testkit::{Adapter, Env, Run};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

const PAK: &str = "Linux/SampleGame/Content/Paks/Game.pak";
const PAK_DIR: &str = "Linux/SampleGame/Content/Paks";
const COMMIT_TIME: i64 = 1_700_000_000;

struct Fixture {
    env: Env,
    archive: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        static ADAPTER: OnceLock<Adapter> = OnceLock::new();
        let env = Env::new(ADAPTER.get_or_init(|| {
            Adapter::new(
                env!("CARGO_MANIFEST_DIR"),
                env!("CARGO_BIN_EXE_oxidepm-unreal"),
            )
        }));
        fs::write(env.project().join("Sample.uproject"), "{}").unwrap();
        let archive = env.project().join("Archive");
        fs::create_dir(&archive).unwrap();
        let fixture = Self { env, archive };
        fixture.write(PAK, &[1; 2048]);
        fixture
    }

    fn write(&self, relative: &str, bytes: &[u8]) -> PathBuf {
        let path = self.archive.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, bytes).unwrap();
        path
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
            .env("GIT_AUTHOR_DATE", format!("@{COMMIT_TIME} +0000"))
            .env("GIT_COMMITTER_DATE", format!("@{COMMIT_TIME} +0000"))
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap().trim().into()
    }

    fn commit(&self) -> String {
        self.git(&["init"]);
        self.git(&["add", "Sample.uproject"]);
        self.git(&["commit", "-m", "Add sample project"]);
        self.git(&["rev-parse", "HEAD"])
    }

    fn manifest(&self, variant: &str, commit: &str, dirty: bool) -> Vec<u8> {
        let bytes = serde_json::to_vec(&json!({
            "schema": "unreal-package",
            "version": 1,
            "variant": variant,
            "project": self.env.project().join("Sample.uproject"),
            "commit": commit,
            "dirty": dirty,
        }))
        .unwrap();
        self.write("package-manifest.json", &bytes);
        bytes
    }

    fn validate(&self, extra: &[&str], code: i32) -> Value {
        result(
            self.env.cli(
                &[
                    &["--json", "unreal-package", "validate", "Archive"][..],
                    extra,
                ]
                .concat(),
            ),
            code,
        )
    }

    fn verify(&self, code: i32) -> Value {
        result(
            self.env
                .cli(&["--json", "unreal-package", "verify", "Archive"]),
            code,
        )
    }
}

fn result(run: Run, code: i32) -> Value {
    assert_eq!(run.code, code, "{}", run.all());
    let reply: Value =
        serde_json::from_str(&run.stdout).unwrap_or_else(|_| panic!("{}", run.all()));
    assert!(reply["result"].is_object(), "{reply}");
    reply["result"].clone()
}

fn check<'a>(reply: &'a Value, code: &str, status: &str) -> &'a Value {
    reply["checks"]
        .as_array()
        .unwrap_or_else(|| panic!("{reply}"))
        .iter()
        .find(|row| row["code"] == code && row["status"] == status)
        .unwrap_or_else(|| panic!("missing {status} {code}: {reply}"))
}

fn modified(path: &Path, seconds: i64) {
    let path = CString::new(path.as_os_str().as_bytes()).unwrap();
    let time = libc::timespec {
        tv_sec: seconds,
        tv_nsec: 0,
    };
    assert_eq!(
        unsafe { libc::utimensat(libc::AT_FDCWD, path.as_ptr(), [time, time].as_ptr(), 0) },
        0,
        "{}",
        std::io::Error::last_os_error()
    );
}

#[test]
fn rejects_sm6_shader_bytecode_and_names_in_a_low_package() {
    let fixture = Fixture::new();
    fixture.commit();
    fixture.write("Shaders/Global.ushaderbytecode", b"prefix\0SF_VULKAN_SM6\0");
    fixture.write("Shaders/Cache-sM6.bin", b"data");
    let reply = fixture.validate(&["--variant", "sm5-low", "--project", "Sample.uproject"], 1);
    assert_eq!(reply["verdict"], "FAIL");
    let hits: Vec<_> = reply["checks"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| row["code"] == "sm6_marker")
        .collect();
    assert_eq!(hits.len(), 2, "{reply}");
    assert_eq!(hits[0]["path"], "Shaders/Cache-sM6.bin");
    assert_eq!(hits[0]["marker"], "SM6");
    assert_eq!(hits[1]["path"], "Shaders/Global.ushaderbytecode");
    assert_eq!(hits[1]["marker"], "SF_VULKAN_SM6");
    let report: Value =
        serde_json::from_slice(&fs::read(fixture.archive.join("validation.json")).unwrap())
            .unwrap();
    assert_eq!(report["verdict"], "FAIL");
}

#[test]
fn clean_sm5_archive_passes_with_a_matching_manifest() {
    let fixture = Fixture::new();
    let commit = fixture.commit();
    let manifest = fixture.manifest("sm5-low", &commit, false);
    fixture.write("Shaders/Global.ushaderbytecode", b"SF_VULKAN_SM5");
    let reply = fixture.validate(&[], 0);
    assert_eq!(reply["verdict"], "PASS");
    check(&reply, "shader_markers", "PASS");
    check(&reply, "freshness", "PASS");
    assert_eq!(
        fs::read(fixture.archive.join("package-manifest.json")).unwrap(),
        manifest
    );
}

#[test]
fn rejects_each_kind_of_missing_or_invalid_pak() {
    let fixture = Fixture::new();
    fixture.commit();
    fs::remove_file(fixture.archive.join(PAK)).unwrap();
    fixture.write("Outside.pak", &[1; 2048]);
    let args = [
        "--dry-run",
        "--json",
        "unreal-package",
        "validate",
        "Archive",
    ];
    let reply = result(fixture.env.cli(&args), 1);
    check(&reply, "no_pak", "FAIL");
    assert!(!fixture.archive.join("SHA256SUMS").exists());
    assert!(!fixture.archive.join("validation.json").exists());
    fixture.write(PAK, &[3; 1024]);
    fixture.write(&format!("{PAK_DIR}/Missing.ucas.utoc"), b"toc");
    fixture.write(
        "Elsewhere/Content/Paks/Missing.ucas.ucas",
        b"unrelated payload",
    );
    let reply = fixture.validate(
        &[
            "--project",
            "Sample.uproject",
            "--min-pak-kib",
            "2",
            "--expect-pak",
            "game.pak",
            "--expect-pak",
            "Other.pak",
        ],
        1,
    );
    assert_eq!(check(&reply, "pak_too_small", "FAIL")["path"], PAK);
    assert_eq!(check(&reply, "missing_pak", "FAIL")["path"], "game.pak");
    assert_eq!(
        reply["checks"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|row| row["code"] == "missing_pak")
            .count(),
        2
    );
    assert_eq!(
        check(&reply, "incomplete_iostore", "FAIL")["path"],
        format!("{PAK_DIR}/Missing.ucas.utoc")
    );
}

#[test]
fn a_paired_iostore_archive_can_pass() {
    let fixture = Fixture::new();
    fixture.commit();
    fs::remove_file(fixture.archive.join(PAK)).unwrap();
    fixture.write(&format!("{PAK_DIR}/Game.utoc"), b"toc");
    fixture.write(&format!("{PAK_DIR}/Game.ucas"), b"payload");
    let reply = fixture.validate(
        &["--project", "Sample.uproject", "--expect-pak", "Game.utoc"],
        0,
    );
    assert_eq!(reply["verdict"], "PASS");
}

#[test]
fn rejects_paks_older_than_the_commit_and_uses_the_newest() {
    let fixture = Fixture::new();
    fixture.commit();
    modified(&fixture.archive.join(PAK), COMMIT_TIME - 1);
    let args = ["--project", "Sample.uproject"];
    let reply = fixture.validate(&args, 1);
    check(&reply, "stale_package", "FAIL");

    let fixture = Fixture::new();
    fixture.commit();
    modified(&fixture.archive.join(PAK), COMMIT_TIME - 1);
    let newer = fixture.write(&format!("{PAK_DIR}/New.pak"), &[2; 1024]);
    modified(&newer, COMMIT_TIME + 1);
    check(&fixture.validate(&args, 0), "freshness", "PASS");
}

#[test]
fn a_manifest_commit_mismatch_fails_and_dirty_is_a_warning() {
    let fixture = Fixture::new();
    fixture.commit();
    fixture.manifest("normal", &"a".repeat(40), true);
    let reply = fixture.validate(&[], 1);
    check(&reply, "commit_mismatch", "FAIL");
    check(&reply, "dirty_tree", "WARN");

    let fixture = Fixture::new();
    let commit = fixture.commit();
    fixture.manifest("normal", &commit, true);
    let reply = fixture.validate(&[], 0);
    check(&reply, "dirty_tree", "WARN");
    assert_eq!(reply["verdict"], "PASS");
}

#[test]
fn missing_project_and_missing_git_produce_partial_pass() {
    for extra in [&[][..], &["--project", "Sample.uproject"][..]] {
        let fixture = Fixture::new();
        let reply = fixture.validate(extra, 1);
        assert_eq!(reply["verdict"], "PARTIAL PASS");
        let row = check(&reply, "freshness", "SKIP");
        assert!(!row["message"].as_str().unwrap().is_empty());
    }
}

#[test]
fn checksums_are_portable_idempotent_and_detect_changes() {
    let fixture = Fixture::new();
    let commit = fixture.commit();
    let manifest = fixture.manifest("normal", &commit, false);
    fixture.write("Other file.txt", b"data");
    fixture.write("assets/SHA256SUMS", b"nested payload");
    let reply = fixture.validate(&[], 0);
    let checksums = fixture.archive.join("SHA256SUMS");
    let bytes = fs::read(&checksums).unwrap();
    let paths: Vec<_> = str::from_utf8(&bytes)
        .unwrap()
        .lines()
        .map(|line| &line[66..])
        .collect();
    assert_eq!(paths, [PAK, "Other file.txt", "assets/SHA256SUMS"]);
    let hash = format!("{:x}", Sha256::digest(&bytes));
    assert_eq!(reply["evidence"]["kind"], "manifest");
    assert_eq!(reply["evidence"]["ref"], checksums.to_str().unwrap());
    assert_eq!(reply["evidence"]["checksum"], hash);
    let report_path = fixture.archive.join("validation.json");
    let report_bytes = fs::read(&report_path).unwrap();
    let report: Value = serde_json::from_slice(&report_bytes).unwrap();
    assert_eq!(report["sha256sums_sha256"], hash);
    let list_mtime = fs::metadata(&checksums).unwrap().modified().unwrap();
    let report_mtime = fs::metadata(&report_path).unwrap().modified().unwrap();
    assert_eq!(fixture.validate(&[], 0), reply);
    assert_eq!(fs::read(&checksums).unwrap(), bytes);
    assert_eq!(fs::read(report_path).unwrap(), report_bytes);
    assert_eq!(
        fs::metadata(&checksums).unwrap().modified().unwrap(),
        list_mtime
    );
    assert_eq!(
        fs::metadata(fixture.archive.join("validation.json"))
            .unwrap()
            .modified()
            .unwrap(),
        report_mtime
    );
    assert_eq!(
        fs::read(fixture.archive.join("package-manifest.json")).unwrap(),
        manifest
    );

    match Command::new("sha256sum")
        .current_dir(&fixture.archive)
        .args(["-c", "SHA256SUMS"])
        .output()
    {
        Ok(output) => assert!(output.status.success(), "{output:?}"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            eprintln!("skipping sha256sum -c because sha256sum is unavailable")
        }
        Err(error) => panic!("sha256sum: {error}"),
    }
    assert_eq!(fixture.verify(0)["verdict"], "PASS");
    fixture.write(PAK, b"changed");
    fs::remove_file(fixture.archive.join("Other file.txt")).unwrap();
    fixture.write("Extra.txt", b"new");
    let reply = fixture.verify(1);
    assert_eq!(check(&reply, "changed_file", "FAIL")["path"], PAK);
    assert_eq!(
        check(&reply, "missing_file", "FAIL")["path"],
        "Other file.txt"
    );
    assert_eq!(check(&reply, "extra_file", "FAIL")["path"], "Extra.txt");
    check(&fixture.validate(&[], 1), "checksum_conflict", "FAIL");
    assert_eq!(fs::read(&checksums).unwrap(), bytes);
}

#[test]
fn existing_checksums_are_never_replaced() {
    let fixture = Fixture::new();
    fixture.commit();
    let sums = fixture.write("SHA256SUMS", b"prior contents\n");
    let reply = fixture.validate(&["--project", "Sample.uproject"], 1);
    check(&reply, "checksum_conflict", "FAIL");
    assert_eq!(fs::read(sums).unwrap(), b"prior contents\n");
}

#[test]
fn an_archive_lock_keeps_checks_from_racing() {
    use rustix::fs::{flock, FlockOperation};

    let fixture = Fixture::new();
    fixture.commit();
    let dir = fs::File::open(&fixture.archive).unwrap();
    flock(&dir, FlockOperation::LockExclusive).unwrap();
    let options = ["--project", "Sample.uproject"];
    check(&fixture.validate(&options, 1), "archive_busy", "FAIL");
    check(&fixture.verify(1), "archive_busy", "FAIL");
    assert!(!fixture.archive.join("SHA256SUMS").exists());
    assert!(!fixture.archive.join("validation.json").exists());
    drop(dir);
    assert_eq!(fixture.validate(&options, 0)["verdict"], "PASS");
}

#[test]
fn unusable_names_are_rejected_without_raw_output() {
    for name in ["name\nwith-linebreak", "with\\backslash", "-dash"] {
        let fixture = Fixture::new();
        fixture.write(name, b"data");
        let run = fixture
            .env
            .cli(&["--json", "unreal-package", "validate", "Archive"]);
        let output = run.all();
        let reply = result(run, 1);
        check(&reply, "unusable_name", "FAIL");
        assert!(!output.contains("name\nwith-linebreak"), "{output:?}");
        assert!(!fixture.archive.join("SHA256SUMS").exists());
    }
    let fixture = Fixture::new();
    let name = format!("x\x1b{}-SM6.bin", "x".repeat(205));
    fixture.write(&name, b"data");
    let reply = fixture.validate(&["--variant", "sm5-low"], 1);
    let path = check(&reply, "sm6_marker", "FAIL")["path"]
        .as_str()
        .unwrap();
    assert_eq!(path.chars().count(), 200);
    assert!(!path.chars().any(char::is_control));
}

#[test]
fn a_symlink_anywhere_fails_and_is_never_followed() {
    let fixture = Fixture::new();
    let outside = tempfile::tempdir().unwrap();
    fs::write(outside.path().join("external.ini"), "PCD3D_SM6").unwrap();
    symlink(outside.path(), fixture.archive.join("linked")).unwrap();
    let reply = fixture.validate(&["--variant", "sm5-low"], 1);
    assert_eq!(
        check(&reply, "symlink_in_package", "FAIL")["path"],
        "linked"
    );
    assert!(!fixture.archive.join("SHA256SUMS").exists());
    let outside_path = outside.path().to_str().unwrap();
    let run = fixture
        .env
        .cli(&["--json", "unreal-package", "validate", outside_path]);
    assert_ne!(run.code, 0, "{}", run.all());
    assert!(!outside.path().join("validation.json").exists());
}

#[test]
fn only_the_first_64_kib_are_scanned_and_large_files_are_streamed() {
    let fixture = Fixture::new();
    fixture.commit();
    let mut shader = vec![b'x'; 64 * 1024];
    shader.extend_from_slice(b"PCD3D_SM6");
    fixture.write("Cache.upipelinecache", &shader);
    let sparse = fixture.write("sparse.ini", b"");
    let file = fs::OpenOptions::new().write(true).open(sparse).unwrap();
    file.set_len(64 * 1024 * 1024 * 1024 + 1).unwrap();
    let preview = result(
        fixture.env.cli(&[
            "--dry-run",
            "--json",
            "unreal-package",
            "validate",
            "Archive",
            "--variant",
            "sm5-low",
        ]),
        1,
    );
    assert_eq!(preview["files_over_64_gib"], 1);
    check(&preview, "shader_markers", "PASS");
    assert!(!fixture.archive.join("SHA256SUMS").exists());
    assert!(!fixture.archive.join("validation.json").exists());
    file.set_len(2 * 1024 * 1024 * 1024).unwrap();
    drop(file);
    let reply = fixture.validate(&["--variant", "sm5-low", "--project", "Sample.uproject"], 0);
    check(&reply, "shader_markers", "PASS");
    assert!(fs::read_to_string(fixture.archive.join("SHA256SUMS"))
        .unwrap()
        .contains("  sparse.ini\n"));
}

#[test]
fn custom_markers_are_checked_for_normal_packages_and_hits_are_capped() {
    let fixture = Fixture::new();
    for i in 0..25 {
        fixture.write(&format!("Config/{i:02}.ini"), b"one NEEDLE two PCD3D_SM6");
    }
    fixture.write("unscanned.txt", b"NEEDLE");
    let reply = fixture.validate(
        &["--shader-marker", "NEEDLE", "--shader-marker", "absent"],
        1,
    );
    let hits: Vec<_> = reply["checks"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|check| check["code"] == "sm6_marker")
        .collect();
    assert_eq!(hits.len(), 20);
    assert!(hits.iter().all(|check| check["marker"] == "NEEDLE"));
    assert_eq!(hits[0]["path"], "Config/00.ini");
    assert_eq!(hits[19]["path"], "Config/19.ini");
}

fn build_low(fixture: &Fixture, stage: &str, code: i32) -> Value {
    let project = fixture.env.project();
    fs::create_dir(project.join("Config")).unwrap();
    fs::write(project.join("Config/DefaultEngine.ini"), "[Engine]\n").unwrap();
    fs::write(project.join("Low.ini"), "[Engine]\nQuality=low\n").unwrap();
    fixture.commit();
    let engine = tempfile::tempdir().unwrap();
    let program = engine.path().join("Engine/Build/BatchFiles/RunUAT.sh");
    fs::create_dir_all(program.parent().unwrap()).unwrap();
    let fake = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-uat");
    fs::write(&program, format!(
        "#!/bin/sh\nset -eu\nfor arg in \"$@\"; do\n  case \"$arg\" in\n    -archivedirectory=*) archive=\"${{arg#-archivedirectory=}}\"; {stage} ;;\n  esac\ndone\nexec '{}' \"$@\"\n",
        fake.display()
    )).unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
    result(
        fixture.env.cli(&[
            "--json",
            "unreal-package",
            "build",
            "--phase",
            "all",
            "--engine",
            engine.path().to_str().unwrap(),
            "--project",
            "Sample.uproject",
            "--variant",
            "sm5-low",
            "--low-config",
            "Low.ini",
        ]),
        code,
    )
}

#[test]
fn build_ends_with_validation_after_restoring_the_low_config() {
    let fixture = Fixture::new();
    let reply = build_low(&fixture, ":", 0);
    assert_eq!(reply["phases"][3]["name"], "validate");
    assert_eq!(reply["phases"][3]["status"], "done");
    assert_eq!(reply["validation"]["verdict"], "PASS");
    assert_eq!(reply["swap"]["restored"], true);
    assert_eq!(
        fs::read(fixture.env.project().join("Config/DefaultEngine.ini")).unwrap(),
        b"[Engine]\n"
    );
}

#[test]
fn an_sm6_marker_in_a_low_build_fails_the_build_and_leaves_the_original_config() {
    let fixture = Fixture::new();
    let reply = build_low(
        &fixture,
        r#"printf 'PCD3D_SM6' > "$archive/Bad.ushaderbytecode""#,
        1,
    );
    assert_eq!(reply["phases"][2]["status"], "done");
    assert_eq!(reply["phases"][3]["status"], "failed");
    assert_eq!(reply["validation"]["verdict"], "FAIL");
    assert_eq!(
        check(&reply["validation"], "sm6_marker", "FAIL")["path"],
        "Bad.ushaderbytecode"
    );
    assert_eq!(reply["swap"]["restored"], true);
    assert_eq!(
        fs::read(fixture.env.project().join("Config/DefaultEngine.ini")).unwrap(),
        b"[Engine]\n"
    );
}
