use std::fs;
use std::io;
use std::os::unix::fs::symlink;
use std::path::PathBuf;
use std::process::Command;

use oxidepm_adapter_proto::messages::{ActorView, InvokeParams};
use oxidepm_adapter_runs::verbs::{execute, Reply};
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
fn detects_dirty_tree_wrong_branch_and_content_mismatches() {
    let project = Project::new();
    fs::write(project.repo.join("loose.txt"), "new").unwrap();
    project.assert_check("clean_tree", "FAIL", "dirty_tree");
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
