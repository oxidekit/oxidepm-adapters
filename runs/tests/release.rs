use std::fs;
use std::io;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;

use oxidepm_adapter_proto::messages::{ActorView, InvokeParams};
use oxidepm_adapter_runs::verbs::{execute, Reply};
use oxidepm_runtime_testkit::hex;
use serde_json::{json, Value};

const MARKER: &str = "ZZ-PLANTED-MARKER";
const END: &str = "This check only reports. It does not tag, push, sign or upload.\n";
const SPEC: &str = r###"
name = "fixture"
repo = "repo"
expected_branch = "fixture"

[version]
file = "VERSION"
pattern = '^version = "([^"]+)"$'

[changelog]
file = "CHANGELOG"
must_contain = "## {version}"

[tests]
summaries = ["tests.json"]

[fresh]
summary = "fresh.json"

[scan]
patterns_file = "patterns.txt"

[artifacts]
dir = "artifacts"
max_artifact_mb = 1
"###;

struct Project {
    _root: tempfile::TempDir,
    cwd: PathBuf,
    state: PathBuf,
    repo: PathBuf,
}

impl Project {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let cwd = root.path().join("project");
        let state = root.path().join("state");
        fs::create_dir(&cwd).unwrap();
        fs::create_dir(&state).unwrap();
        Self::at(root, cwd, state)
    }

    fn at(root: tempfile::TempDir, cwd: PathBuf, state: PathBuf) -> Self {
        let repo = cwd.join("repo");
        fs::create_dir(&repo).unwrap();
        fs::create_dir(cwd.join("artifacts")).unwrap();
        let project = Self {
            _root: root,
            cwd,
            state,
            repo,
        };
        project.git(&["init", "--quiet", "--initial-branch=fixture"]);
        fs::write(project.repo.join("VERSION"), "version = \"1.2.3\"\n").unwrap();
        fs::write(project.repo.join("CHANGELOG"), "# Changes\n## 1.2.3\n").unwrap();
        fs::write(project.repo.join("notes.txt"), "ordinary text\n").unwrap();
        project.commit();
        project.git(&["tag", "fixture-base"]);
        project.spec(SPEC);
        fs::write(
            project.cwd.join("patterns.txt"),
            format!("# Fixture patterns\n{MARKER}\n"),
        )
        .unwrap();
        fs::write(project.cwd.join("artifacts/fixture.bin"), b"abc").unwrap();
        project.evidence();
        project
    }

    fn git(&self, args: &[&str]) -> String {
        let output = Command::new(oxidepm_adapter_runs::exec::resolve("git", &self.repo).unwrap())
            .args(args)
            .env_clear()
            .env("HOME", self._root.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_AUTHOR_NAME", "Fixture")
            .env("GIT_AUTHOR_EMAIL", "fixture@example.test")
            .env("GIT_COMMITTER_NAME", "Fixture")
            .env("GIT_COMMITTER_EMAIL", "fixture@example.test")
            .current_dir(&self.repo)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().into()
    }

    fn commit(&self) {
        self.git(&["add", "--all"]);
        self.git(&["commit", "--quiet", "-m", "Save fixture contents"]);
    }

    fn spec(&self, text: &str) {
        fs::write(self.cwd.join("release.toml"), text).unwrap();
    }

    fn summary(&self, file: &str) -> Value {
        serde_json::from_slice(&fs::read(self.cwd.join(file)).unwrap()).unwrap()
    }

    fn write_summary(&self, file: &str, value: &Value) {
        fs::write(self.cwd.join(file), serde_json::to_vec(value).unwrap()).unwrap();
    }

    fn evidence(&self) {
        let head = self.git(&["rev-parse", "HEAD"]);
        let tree = self.git(&["rev-parse", "HEAD^{tree}"]);
        let row = |id| {
            json!({
                "id": id, "verdict": "PASS", "code": null, "text": "passed",
                "log": "runs/logs/fixture.log", "log_sha256": "0".repeat(64), "ended_ms": 1
            })
        };
        for (file, id, rows) in [
            ("tests.json", "test-fixture", vec![row("tests")]),
            (
                "fresh.json",
                "fresh-fixture",
                vec![row("clone"), row("smoke"), row("status"), row("scan")],
            ),
        ] {
            self.write_summary(
                file,
                &json!({
                    "schema": "runs-summary", "version": 1, "run_id": id, "campaign": id,
                    "source_id": head, "tree_hash": tree, "verdict": "PASS", "rows": rows,
                    "areas_declared": [], "areas_covered": [], "finished_ms": 2
                }),
            );
        }
    }

    fn call(&self, dry_run: bool) -> io::Result<Reply> {
        execute(
            &self.state,
            &InvokeParams {
                verb: "runs-release".into(),
                argv: vec!["preflight".into(), "release.toml".into()],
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

    fn check<'a>(&self, reply: &'a Reply, id: &str) -> &'a Value {
        reply.data["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|check| check["id"] == id)
            .unwrap()
    }

    fn assert_check(&self, id: &str, status: &str, code: &str) -> Reply {
        let reply = self.call(false).unwrap();
        let check = self.check(&reply, id);
        assert_eq!(check["status"], status, "{}", reply.text);
        assert_eq!(check["code"], code, "{}", reply.text);
        reply
    }

    fn private_json(&self, reply: &Reply, field: &str) -> (Value, String) {
        let path = self.state.join(reply.data[field].as_str().unwrap());
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let bytes = fs::read(path).unwrap();
        assert_eq!(reply.data[format!("{field}_sha256")], hex(&bytes));
        (
            serde_json::from_slice(&bytes).unwrap(),
            String::from_utf8(bytes).unwrap(),
        )
    }

    fn assert_agreement(&self, reply: &Reply, ready: bool) {
        let (report, report_text) = self.private_json(reply, "report");
        let (summary, summary_text) = self.private_json(reply, "summary");
        assert_eq!(reply.exit_code, i32::from(!ready));
        assert_eq!(
            reply.data["readiness"],
            if ready { "READY" } else { "NOT READY" }
        );
        assert_eq!(reply.data["verdict"], if ready { "PASS" } else { "FAIL" });
        for key in ["checks", "readiness", "verdict", "scan", "artifacts"] {
            assert_eq!(reply.data[key], report[key], "{key}");
        }
        for key in ["run_id", "source_id", "tree_hash", "verdict"] {
            assert_eq!(report[key], summary[key], "{key}");
        }
        for (row, check) in summary["rows"]
            .as_array()
            .unwrap()
            .iter()
            .zip(report["checks"].as_array().unwrap())
        {
            assert_eq!(row["id"], check["id"]);
            assert_eq!(
                row["verdict"],
                if check["status"] == "FAIL" {
                    "FAIL"
                } else {
                    "PASS"
                }
            );
            assert_eq!(row["log"], reply.data["report"]);
            assert_eq!(row["log_sha256"], reply.data["report_sha256"]);
        }
        assert_eq!(
            summary["rows"].as_array().unwrap().len(),
            report["checks"].as_array().unwrap().len()
        );
        for text in [
            &reply.text,
            &reply.data.to_string(),
            &report_text,
            &summary_text,
        ] {
            assert!(!text.contains(MARKER));
        }
        assert!(reply.text.ends_with(END), "{}", reply.text);
    }
}

#[test]
fn previews_the_checklist_without_changing_repository_or_state() {
    let project = Project::new();
    let index = fs::read(project.repo.join(".git/index")).unwrap();
    let reply = project.call(true).unwrap();
    assert_eq!(reply.exit_code, 0);
    assert_eq!(reply.data["dry_run"], true);
    assert_eq!(
        reply.data["checks"],
        json!([
            "clean_tree",
            "branch",
            "version",
            "changelog",
            "tests",
            "fresh_clone",
            "scan",
            "artifacts"
        ])
    );
    assert!(!reply.text.contains(MARKER));
    assert!(reply.text.ends_with(END));
    assert_eq!(fs::read(project.repo.join(".git/index")).unwrap(), index);
    assert_eq!(fs::read_dir(&project.state).unwrap().count(), 0);
}

#[test]
fn rejects_unknown_fields_and_unsafe_input_paths() {
    let project = Project::new();
    let outside = project._root.path().join("outside");
    fs::create_dir(&outside).unwrap();
    symlink(&outside, project.cwd.join("linked")).unwrap();
    symlink(&outside, project.repo.join("linked")).unwrap();
    for (old, new) in [
        ("name =", "extra = true\nname ="),
        ("[version]", "[version]\nextra = true"),
        ("repo = \"repo\"", "repo = \"../project/repo\""),
        ("repo = \"repo\"", "repo = \"linked\""),
        ("file = \"VERSION\"", "file = \"../VERSION\""),
        ("file = \"VERSION\"", "file = \"linked/VERSION\""),
        ("\"tests.json\"", "\"linked/some.json\""),
        ("\"patterns.txt\"", "\"../patterns.txt\""),
        ("\"artifacts\"", "\"linked\""),
        (
            "pattern = '^version = \"([^\"]+)\"$'",
            "pattern = 'version'",
        ),
        (
            "expected_branch = \"fixture\"",
            "expected_branch = \"refs/heads/fixture\"",
        ),
    ] {
        assert!(SPEC.contains(old), "{old}");
        project.spec(&SPEC.replace(old, new));
        let error = project.call(true).unwrap_err();
        assert!(
            !error.to_string().contains("unknown verb"),
            "{old}: {error}"
        );
    }
    fs::remove_file(project.cwd.join("release.toml")).unwrap();
    symlink(
        project._root.path().join("missing.toml"),
        project.cwd.join("release.toml"),
    )
    .unwrap();
    let error = project.call(true).unwrap_err();
    assert!(!error.to_string().contains("unknown verb"), "{error}");
}

#[test]
fn classifies_the_release_verb_and_keeps_the_existing_grant() {
    let manifest: Value = serde_json::from_str(include_str!("../manifest.json")).unwrap();
    let verbs = manifest["provides"]["verbs"].as_array().unwrap();
    let verb = verbs
        .iter()
        .find(|verb| verb["name"] == "runs-release")
        .unwrap();
    assert_eq!(
        verb,
        &json!({
            "name": "runs-release", "summary": "Check local release evidence and save a private report.",
            "tier": "caution", "mode": "relayed", "writes": true, "dry_run": true,
            "max_runtime_secs": 900, "args_summary": "preflight SPEC"
        })
    );
    assert_eq!(
        manifest["permissions"],
        json!({
            "host": {"level": "read", "scope": "opted-in"}, "events": [], "env_pass": [],
            "network": {"mode": "none"}, "fs": {"read": ["any"], "write": ["$STATE", "$CWD"]},
            "spawn": {"mode": "any"}, "memory_mb": 128, "requires_enforcement": ["network", "fs_write"]
        })
    );
    assert_eq!(
        verbs
            .iter()
            .filter(|verb| verb["name"] == "runs-release")
            .count(),
        1
    );
}

#[test]
fn a_clean_repository_has_a_ready_private_report_and_summary() {
    let project = Project::new();
    let index = fs::read(project.repo.join(".git/index")).unwrap();
    let reply = project.call(false).unwrap();
    project.assert_agreement(&reply, true);
    assert_eq!(reply.data["source_id"], project.git(&["rev-parse", "HEAD"]));
    assert_eq!(
        reply.data["tree_hash"],
        project.git(&["rev-parse", "HEAD^{tree}"])
    );
    assert_eq!(
        reply.data["artifacts"]["checksums"],
        format!("{}  fixture.bin\n", hex(b"abc"))
    );
    assert_eq!(fs::read(project.repo.join(".git/index")).unwrap(), index);
}

#[test]
fn detects_dirty_tree_wrong_branch_and_content_mismatches() {
    let project = Project::new();
    fs::write(project.repo.join("loose.txt"), "new").unwrap();
    project.assert_agreement(
        &project.assert_check("clean_tree", "FAIL", "dirty_tree"),
        false,
    );
    fs::remove_file(project.repo.join("loose.txt")).unwrap();
    project.spec(&SPEC.replace(
        "expected_branch = \"fixture\"",
        "expected_branch = \"other\"",
    ));
    project.assert_check("branch", "FAIL", "branch_mismatch");
    project.spec(SPEC);
    fs::write(project.repo.join("VERSION"), "other = \"1.2.3\"\n").unwrap();
    project.commit();
    project.evidence();
    project.assert_check("version", "FAIL", "version_mismatch");
    fs::write(project.repo.join("VERSION"), "version = \"1.2.4\"\n").unwrap();
    project.commit();
    project.evidence();
    project.assert_check("changelog", "FAIL", "changelog_mismatch");
}

#[test]
fn evidence_must_match_both_object_ids_and_have_a_consistent_verdict() {
    let project = Project::new();
    let tests = project.summary("tests.json");
    let fresh = project.summary("fresh.json");
    for (field, wrong) in [
        ("schema", json!("other")),
        ("version", json!(2)),
        ("extra", json!(true)),
        ("rows", json!([])),
        ("areas_covered", json!(["unlisted"])),
    ] {
        let mut summary = tests.clone();
        summary[field] = wrong;
        project.write_summary("tests.json", &summary);
        project.assert_check("tests", "FAIL", "invalid_summary");
    }
    for field in ["source_id", "tree_hash"] {
        let mut summary = tests.clone();
        summary[field] = json!("0".repeat(40));
        project.write_summary("tests.json", &summary);
        project.assert_check("tests", "FAIL", "stale_summary");
        let mut summary = fresh.clone();
        summary[field] = json!("0".repeat(40));
        project.write_summary("fresh.json", &summary);
        project.assert_check("fresh_clone", "FAIL", "stale_summary");
    }
    project.write_summary("fresh.json", &tests);
    project.assert_check("fresh_clone", "FAIL", "invalid_summary");
    let mut partial = tests.clone();
    partial["areas_declared"] = json!(["first", "second"]);
    partial["areas_covered"] = json!(["first"]);
    partial["rows"][0]["area"] = json!("first");
    partial["verdict"] = json!("PARTIAL PASS");
    project.write_summary("tests.json", &partial);
    project.assert_check("tests", "FAIL", "partial");
    project.spec(&SPEC.replace("[\"tests.json\"]", "[]"));
    project.assert_check("tests", "FAIL", "no_test_evidence");
}

#[test]
fn reports_only_locations_for_tree_and_added_line_hits() {
    let project = Project::new();
    fs::write(
        project.repo.join("notes.txt"),
        format!("ordinary text\nprivate {MARKER} suffix\n"),
    )
    .unwrap();
    project.commit();
    project.evidence();
    project.spec(&SPEC.replace("[scan]", "[scan]\nsince_tag = 'fixture-base'"));
    let reply = project.assert_check("scan", "FAIL", "scan_hits");
    project.assert_agreement(&reply, false);
    assert_eq!(
        reply.data["scan"]["hits"],
        json!([
            {"source":"tree", "path":"notes.txt", "line":2, "pattern_index":1},
            {"source":"diff", "path":"notes.txt", "line":2, "pattern_index":1}
        ])
    );
    project.git(&["tag", "fixture-next"]);
    fs::write(
        project.repo.join("notes.txt"),
        format!("ordinary text\nprivate {MARKER} suffix\nordinary addition\n"),
    )
    .unwrap();
    project.commit();
    project.evidence();
    project.spec(&SPEC.replace("[scan]", "[scan]\nsince_tag = 'fixture-next'"));
    let reply = project.assert_check("scan", "FAIL", "scan_hits");
    assert_eq!(reply.data["scan"]["hits"].as_array().unwrap().len(), 1);
}

#[test]
fn a_missing_invalid_or_incomplete_scan_cannot_be_waived() {
    let project = Project::new();
    let known =
        "\n[[known_red]]\nid = 'scan'\nreason = 'Fixture exception'\nexpires = 2099-12-31\n";
    project.spec(&format!("{SPEC}{known}"));
    let file = project.cwd.join("patterns.txt");
    fs::remove_file(&file).unwrap();
    project.assert_agreement(&project.assert_check("scan", "FAIL", "no_patterns"), false);
    for (pattern, code) in [
        ("# only comments\n", "no_patterns"),
        ("[", "invalid_patterns"),
    ] {
        fs::write(&file, pattern).unwrap();
        project.assert_check("scan", "FAIL", code);
        assert!(project.call(true).is_err());
    }
    fs::write(&file, MARKER).unwrap();
    project.spec(&format!(
        "{}{known}",
        SPEC.replace("[scan]", "[scan]\nsince_tag = 'missing-tag'")
    ));
    project.assert_check("scan", "FAIL", "scan_incomplete");
    project.spec(&format!("{SPEC}{known}"));
    fs::write(project.repo.join("notes.txt"), MARKER).unwrap();
    project.commit();
    project.evidence();
    project.assert_agreement(&project.assert_check("scan", "FAIL", "scan_hits"), false);
}

#[test]
fn caps_scan_findings_and_accounts_for_policy_skips() {
    let project = Project::new();
    fs::write(project.repo.join("binary"), b"binary\0content").unwrap();
    fs::File::create(project.repo.join("large"))
        .unwrap()
        .set_len(2 * 1024 * 1024 + 1)
        .unwrap();
    symlink(
        project._root.path().join("unavailable"),
        project.repo.join("linked"),
    )
    .unwrap();
    fs::write(
        project.repo.join("notes.txt"),
        format!("{MARKER}\n").repeat(220),
    )
    .unwrap();
    project.commit();
    project.evidence();
    let reply = project.assert_check("scan", "FAIL", "scan_hits");
    project.assert_agreement(&reply, false);
    assert_eq!(reply.data["scan"]["hits"].as_array().unwrap().len(), 200);
    assert_eq!(reply.data["scan"]["hits_truncated"], true);
    assert_eq!(reply.data["scan"]["complete"], true);
    assert_eq!(reply.data["scan"]["tree"]["binary"], 1);
    assert_eq!(reply.data["scan"]["tree"]["oversize"], 1);
    assert_eq!(reply.data["scan"]["tree"]["non_regular"], 1);
}

#[test]
fn known_failures_have_expiry_and_artifacts_never_follow_symlinks() {
    let project = Project::new();
    let artifacts = project.cwd.join("artifacts");
    fs::File::create(artifacts.join("large.bin"))
        .unwrap()
        .set_len(1024 * 1024 + 1)
        .unwrap();
    symlink(Path::new("../patterns.txt"), artifacts.join("linked")).unwrap();
    symlink(Path::new("../missing"), artifacts.join("broken")).unwrap();
    let reply = project.assert_check("artifacts", "FAIL", "artifact_too_large");
    assert_eq!(reply.data["artifacts"]["symlinks_skipped"], 2);
    assert_eq!(
        reply.data["artifacts"]["checksums"],
        format!("{}  fixture.bin\n", hex(b"abc"))
    );
    for (expires, status, ready) in [
        ("2099-12-31", "KNOWN-RED", true),
        ("2000-01-01", "FAIL", false),
    ] {
        fs::write(
            project.cwd.join("known.toml"),
            format!(
                "[[known_red]]\nid = 'artifacts'\nreason = 'Fixture size'\nexpires = '{expires}'\n"
            ),
        )
        .unwrap();
        project.spec(&SPEC.replace(
            "expected_branch",
            "known_red_file = 'known.toml'\nexpected_branch",
        ));
        let reply = project.assert_check("artifacts", status, "artifact_too_large");
        assert_eq!(
            project.check(&reply, "artifacts")["known_red"]["expired"],
            !ready
        );
        project.assert_agreement(&reply, ready);
    }
    project.spec(&format!(
        "{SPEC}\n[[known_red]]\nid = 'artifacts'\nreason = 'Fixture'\nexpires = '2099-02-29'\n"
    ));
    assert!(project.call(true).is_err());
}

#[test]
fn a_byte_limited_scan_is_not_ready_even_without_hits() {
    let project = Project::new();
    let contents = "x".repeat(2 * 1024 * 1024);
    for n in 0..34 {
        fs::write(project.repo.join(format!("large-{n:02}.txt")), &contents).unwrap();
    }
    project.commit();
    project.evidence();
    let reply = project.assert_check("scan", "FAIL", "scan_incomplete");
    project.assert_agreement(&reply, false);
    assert_eq!(reply.data["scan"]["complete"], false);
    assert_eq!(reply.data["scan"]["hits"], json!([]));
    let scanned = reply.data["scan"]["tree"]["scanned"].as_u64().unwrap();
    let paths = reply.data["scan"]["tree"]["paths"].as_u64().unwrap();
    assert!(scanned > 0 && scanned < paths);
}

#[test]
fn reads_summaries_written_by_runs_exec_and_runs_fresh() {
    let project = Project::new();
    let head = project.git(&["rev-parse", "HEAD"]);
    let tree = project.git(&["rev-parse", "HEAD^{tree}"]);
    let mut call = InvokeParams {
        verb: "runs-exec".into(),
        argv: [
            "check",
            "--source",
            &head,
            "--tree",
            &tree,
            "--pass-line",
            "^OK$",
            "--",
            "/bin/sh",
            "-c",
            "echo OK",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect(),
        cwd: project.cwd.to_str().unwrap().into(),
        dry_run: false,
        actor: ActorView {
            class: "human".into(),
            label: "cli".into(),
        },
        tty: false,
    };
    let tests = execute(&project.state, &call).unwrap();
    assert_eq!(tests.exit_code, 0, "{}", tests.text);
    fs::write(
        project.cwd.join("clone.toml"),
        r#"
name = "fixture-clone"
source = "repo"

[[steps]]
id = "check"
argv = ["sh", "-c", "test -f VERSION && echo OK"]
timeout_secs = 5
pass_line = "^OK$"
"#,
    )
    .unwrap();
    call.verb = "runs-fresh".into();
    call.argv = vec!["clone".into(), "clone.toml".into()];
    let fresh = execute(&project.state, &call).unwrap();
    assert_eq!(fresh.exit_code, 0, "{}", fresh.text);
    let tests_summary = tests.data["detail"]["summary"].as_str().unwrap();
    let fresh_summary = fresh.data["summary"].as_str().unwrap();
    project.spec(
        &SPEC
            .replace("tests.json", tests_summary)
            .replace("fresh.json", fresh_summary),
    );
    project.assert_agreement(&project.call(false).unwrap(), true);
}

#[test]
fn refuses_a_hidden_worktree_change() {
    let project = Project::new();
    project.git(&["update-index", "--assume-unchanged", "notes.txt"]);
    fs::write(project.repo.join("notes.txt"), "changed\n").unwrap();
    let reply = project.assert_check("clean_tree", "FAIL", "dirty_tree");
    project.assert_agreement(&reply, false);
}

#[test]
fn opens_preflight_through_the_relay() {
    use oxidepm_runtime_testkit::{Adapter, Env};

    let env = Env::bare(&[]);
    let status = env.rpc(json!({"type": "daemon_status"}));
    if status["sandbox"]["landlock_unix_connect"].as_bool() == Some(false) {
        use std::io::Write;
        writeln!(
            io::stderr().lock(),
            "Skipping preflight daemon fixture: the daemon reports no pathname socket enforcement."
        )
        .unwrap();
        return;
    }
    assert_eq!(status["sandbox"]["landlock_unix_connect"], true);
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
    let project = Project::at(
        tempfile::tempdir().unwrap(),
        env.project(),
        env.adapter_state_dir("runs"),
    );
    let index = fs::read(project.repo.join(".git/index")).unwrap();
    let preview = env.cli_raw(&[
        "--json",
        "--dry-run",
        "runs-release",
        "preflight",
        "release.toml",
    ]);
    assert_eq!(preview.code, 0, "{}", preview.all());
    let preview: Value = serde_json::from_str(&preview.stdout).unwrap();
    assert_eq!(preview["result"]["dry_run"], true);
    assert!(!project.state.join("runs/reports").exists());

    let ready = env.cli_raw(&["--json", "runs-release", "preflight", "release.toml"]);
    assert_eq!(ready.code, 0, "{}\n{}", ready.all(), env.daemon_stderr());
    let data: Value = serde_json::from_str(&ready.stdout).unwrap();
    let result = &data["result"];
    assert_eq!(result["readiness"], "READY");
    assert_eq!(result["verdict"], "PASS");
    let report = fs::read(project.state.join(result["report"].as_str().unwrap())).unwrap();
    let summary = fs::read(project.state.join(result["summary"].as_str().unwrap())).unwrap();
    assert_eq!(result["report_sha256"], hex(&report));
    assert_eq!(result["summary_sha256"], hex(&summary));
    let report: Value = serde_json::from_slice(&report).unwrap();
    let summary: Value = serde_json::from_slice(&summary).unwrap();
    assert_eq!(report["checks"], result["checks"]);
    assert_eq!(report["verdict"], summary["verdict"]);
    assert_eq!(fs::read(project.repo.join(".git/index")).unwrap(), index);
}

#[test]
fn release_sources_contain_only_read_operations() {
    let pattern =
        regex::Regex::new(r"(?:^|[^.\w])(?:pu[s]h\b|tag\s+-|remote\s+add\b|git\s+tag\b)").unwrap();
    for entry in fs::read_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("src/release")).unwrap() {
        let path = entry.unwrap().path();
        let contents = fs::read_to_string(&path).unwrap();
        let production = contents
            .split_once("#[cfg(test)]")
            .map_or(contents.as_str(), |(code, _)| code);
        assert!(
            !pattern.is_match(production),
            "unexpected Git operation in {}",
            path.display()
        );
    }
}

#[test]
fn runs_the_documented_release_spec_on_a_fixture_repository() {
    let project = Project::new();
    let example = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/release-sample.toml");
    project.spec(&fs::read_to_string(example).unwrap());
    let reply = project.call(false).unwrap();
    project.assert_agreement(&reply, true);
    assert_eq!(reply.data["scan"]["diff"]["paths"], 0);
}
