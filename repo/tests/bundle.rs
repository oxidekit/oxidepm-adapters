mod support;

use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};

use oxidepm_adapter_kit::scrub::digest_hex;
use oxidepm_adapter_repo::RepoCommands;
use oxidepm_core::paths::Paths;
use oxidepm_runtime_testkit::wait_for;
use serde_json::{json, Value};
use support::{configure, git, git_command, git_text, Fixture, Service};

const ALLOW: &str = r#"author_allow = ["fixture@example.test"]"#;

struct Transfer {
    src: Fixture,
    dst: PathBuf,
    handoff: PathBuf,
}

impl Transfer {
    fn new() -> Self {
        let src = Fixture::new();
        let dst = src.root.path().join("receiver");
        git(&src.repo, ["clone", "-q", ".", dst.to_str().unwrap()]);
        let handoff = src.root.path().join("handoff");
        fs::create_dir(&handoff).unwrap();
        src.commit_file("src/data", "first\nsecond\n");
        Self { src, dst, handoff }
    }

    fn config(&self, state: &Path, repo: &Path, rules: &str) {
        let handoff = toml::Value::String(self.handoff.to_str().unwrap().into());
        configure(state, repo, &format!("{rules}\n[handoff]\ndir = {handoff}"));
    }

    fn create(&self) -> Value {
        self.config(&self.src.state, &self.src.repo, ALLOW);
        self.run(&[
            "create",
            "example",
            "--range",
            "HEAD^..main",
            "--out",
            "change.bundle",
        ])
    }

    fn verify(&self, rules: &str) -> Value {
        self.config(&self.src.state, &self.dst, rules);
        self.run(&["verify", "example", "change.bundle"])
    }

    fn run(&self, args: &[&str]) -> Value {
        RepoCommands::new(&self.src.state).bundle(args).verdict
    }

    fn bundle(&self) -> PathBuf {
        self.handoff.join("change.bundle")
    }

    fn write_digest(&self) {
        let digest = digest_hex(&fs::read(self.bundle()).unwrap());
        fs::write(
            self.handoff.join("change.bundle.sha256"),
            format!("{digest}  change.bundle\n"),
        )
        .unwrap();
    }
}

fn assert_code(result: &Value, code: &str) {
    assert_eq!(result["code"], code, "{result}");
    assert_eq!(result["ok"], code == "OK", "{result}");
}

#[test]
fn good_bundle_verifies_and_is_audited() {
    let transfer = Transfer::new();
    let Some(creator) = Service::start(&transfer.src.repo, Some(&transfer.handoff)) else {
        return;
    };
    transfer.config(&creator.state(), &transfer.src.repo, ALLOW);
    let (run, created) = creator.run(&[
        "bundle",
        "create",
        "example",
        "--range",
        "HEAD^..main",
        "--out",
        "change.bundle",
    ]);
    assert_eq!(run.code, 0, "{}", run.all());
    assert_code(&created, "OK");
    assert_eq!(created["commits"], 1);
    assert_eq!(
        created["size_bytes"],
        fs::metadata(transfer.bundle()).unwrap().len()
    );
    assert_eq!(created["heads"][0]["name"], "refs/heads/main");

    let receiver = Service::start(&transfer.dst, Some(&transfer.handoff))
        .expect("creator and receiver use the same kernel");
    transfer.config(&receiver.state(), &transfer.dst, ALLOW);
    let (run, verified) = receiver.run(&["bundle", "verify", "example", "change.bundle"]);
    assert_eq!(run.code, 0, "{}", run.all());
    assert_code(&verified, "OK");
    assert!(run.all().contains("verified: ready for you to push"));
    assert!(run.all().contains("fetch remote-tracking refs first"));
    for (service, action) in [(&creator, "create"), (&receiver, "verify")] {
        let log = Paths::new(&service.env.home).audit_log();
        assert!(
            wait_for(5, || {
                fs::read_to_string(&log).is_ok_and(|contents| {
                    contents
                        .lines()
                        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                        .any(|entry| {
                            entry["adapter"]["name"] == "repo"
                                && entry["adapter"]["event"] == "note"
                        })
                })
            }),
            "{}",
            fs::read_to_string(&log).unwrap_or_default()
        );
        let notes: Vec<_> = fs::read_dir(service.state().join("bundle-audit"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        assert_eq!(notes.len(), 1);
        let note = fs::read_to_string(&notes[0]).unwrap();
        assert_eq!(
            fs::metadata(&notes[0]).unwrap().permissions().mode() & 0o777,
            0o600
        );
        for field in [
            format!("bundle {action}"),
            "repo=\"example\"".into(),
            "file=\"change.bundle\"".into(),
            "code=OK".into(),
            "commits=1".into(),
            "heads=1".into(),
            format!("bytes={}", created["size_bytes"]),
        ] {
            assert!(note.contains(&field), "{note}");
        }
    }
}

#[test]
fn tampered_bundle_fails_with_bad_digest() {
    let transfer = Transfer::new();
    assert_code(&transfer.create(), "OK");
    let mut bytes = fs::read(transfer.bundle()).unwrap();
    let end = bytes.len() - 1;
    bytes[end] ^= 1;
    fs::write(transfer.bundle(), bytes).unwrap();
    assert_code(&transfer.verify(ALLOW), "BAD_DIGEST");
}

#[test]
fn wrong_base_fails_with_bad_ancestry() {
    let transfer = Transfer::new();
    assert_code(&transfer.create(), "OK");
    let independent = Fixture::new();
    // The new clone is deliberately empty, so it lacks the bundle prerequisite.
    let empty = independent.root.path().join("empty");
    fs::create_dir(&empty).unwrap();
    git(&empty, ["init", "--bare"]);
    transfer.config(&transfer.src.state, &empty, ALLOW);
    assert_code(
        &transfer.run(&["verify", "example", "change.bundle"]),
        "BAD_ANCESTRY",
    );
}

#[test]
fn wrong_author_and_out_of_range_date_fail_with_distinct_codes() {
    let transfer = Transfer::new();
    fs::write(transfer.src.repo.join("second"), "more\n").unwrap();
    git(&transfer.src.repo, ["add", "."]);
    git_text(
        git_command(&transfer.src.repo)
            .args(["commit", "-m", "second"])
            .env("GIT_COMMITTER_EMAIL", "second@example.test")
            .env("GIT_COMMITTER_DATE", "2026-02-02T01:02:03Z")
            .output()
            .unwrap(),
    );
    transfer.config(&transfer.src.state, &transfer.src.repo, ALLOW);
    assert_code(
        &transfer.run(&[
            "create",
            "example",
            "--range",
            "HEAD~2..main",
            "--out",
            "change.bundle",
        ]),
        "OK",
    );
    assert_code(&transfer.verify(ALLOW), "BAD_AUTHOR");
    assert_code(
        &transfer.verify(
            r#"
author_allow = ["fixture@example.test", "second@example.test"]
date_min = "2026-01-01T00:00:00Z"
date_max = "2026-01-31T23:59:59Z"
"#,
        ),
        "BAD_DATE",
    );
}

#[test]
fn frozen_file_and_oversize_fail() {
    let transfer = Transfer::new();
    assert_code(&transfer.create(), "OK");
    assert_code(
        &transfer.verify(&format!("{ALLOW}\nfrozen = [\"src/**\"]")),
        "BAD_FROZEN",
    );
    assert_code(
        &transfer.verify(&format!("{ALLOW}\ntotal_max_lines = 1")),
        "BAD_SIZE",
    );
    assert_code(
        &transfer.verify(&format!("{ALLOW}\nmax_bundle_bytes = 1")),
        "BAD_SIZE",
    );
    let warn = transfer.verify(&format!(
        "{ALLOW}\nfrozen = [\"src/**\"]\ntotal_max_lines = 1\nbundle_gates = \"warn\""
    ));
    assert_code(&warn, "OK");
    for code in ["BAD_FROZEN", "BAD_SIZE"] {
        assert!(warn["details"].to_string().contains(code), "{warn}");
    }
    transfer.config(
        &transfer.src.state,
        &transfer.src.repo,
        "max_bundle_bytes = 1",
    );
    assert_code(
        &transfer.run(&[
            "create",
            "example",
            "--range",
            "HEAD^..main",
            "--out",
            "large.bundle",
        ]),
        "BAD_SIZE",
    );
    assert!(!transfer.handoff.join("large.bundle").exists());
    assert!(!transfer.handoff.join("large.bundle.sha256").exists());
}

#[test]
fn verify_never_changes_the_real_repo() {
    let transfer = Transfer::new();
    assert_code(&transfer.create(), "OK");
    let refs_before = git(&transfer.dst, ["show-ref"]);
    let objects_before = git(&transfer.dst, ["count-objects", "-v"]);
    assert_code(&transfer.verify(ALLOW), "OK");
    assert_eq!(git(&transfer.dst, ["show-ref"]), refs_before);
    assert_eq!(git(&transfer.dst, ["count-objects", "-v"]), objects_before);
}

#[test]
fn scratch_repo_is_removed_even_after_failure() {
    let transfer = Transfer::new();
    assert_code(&transfer.create(), "OK");
    let scratch = transfer.src.state.join("scratch");
    fs::create_dir(scratch.join("repo-bundle-old")).unwrap();
    assert_code(
        &transfer.verify("author_allow = [\"someone@example.test\"]"),
        "BAD_AUTHOR",
    );
    assert_eq!(fs::read_dir(scratch).unwrap().count(), 0);
}

#[test]
fn out_path_outside_the_handoff_dir_is_refused() {
    let transfer = Transfer::new();
    transfer.config(&transfer.src.state, &transfer.src.repo, ALLOW);
    let outside = transfer.src.root.path().join("outside.bundle");
    for file in [outside.to_str().unwrap(), "../outside.bundle"] {
        assert_code(
            &transfer.run(&["create", "example", "--range", "HEAD^..main", "--out", file]),
            "BAD_FORMAT",
        );
        assert!(!outside.exists());
    }
}

#[test]
fn a_bundle_with_hook_config_or_odd_refs_is_inert() {
    let transfer = Transfer::new();
    let marker = transfer.src.root.path().join("hook-called");
    let hooks = transfer.dst.join(".git/hooks");
    let hook = hooks.join("reference-transaction");
    fs::write(&hook, format!("#!/bin/sh\n: > '{}'\n", marker.display())).unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o700)).unwrap();
    git(
        &transfer.dst,
        ["config", "core.hooksPath", hooks.to_str().unwrap()],
    );
    transfer
        .src
        .commit_file("fixture/hook-settings", "hooksPath = example\n");
    let odd = "refs/notes/fixture";
    git(&transfer.src.repo, ["update-ref", odd, "HEAD"]);
    git(
        &transfer.src.repo,
        [
            "bundle",
            "create",
            transfer.bundle().to_str().unwrap(),
            "refs/heads/main",
            odd,
            "^HEAD~2",
        ],
    );
    transfer.write_digest();
    let result = transfer.verify(ALLOW);
    assert_code(&result, "BAD_FORMAT");
    assert!(!marker.exists());
    assert!(!git(&transfer.dst, ["show-ref"]).contains(odd));

    // A bundle advertising only a monitored branch ref verifies cleanly without running hooks.
    git(
        &transfer.src.repo,
        [
            "bundle",
            "create",
            transfer.bundle().to_str().unwrap(),
            "refs/heads/main",
            "^HEAD~2",
        ],
    );
    transfer.write_digest();
    assert_code(&transfer.verify(ALLOW), "OK");
    assert!(!marker.exists());
}

#[test]
fn no_push_string_or_call_in_the_crate() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    for file in fs::read_dir(src).unwrap() {
        let path = file.unwrap().path();
        if path.extension().is_some_and(|ext| ext == "rs") {
            let text = fs::read_to_string(&path).unwrap();
            assert!(!text.contains("\"push\""), "{}", path.display());
        }
    }
}

#[test]
fn invalid_tip_empty_range_and_existing_files_are_refused() {
    let transfer = Transfer::new();
    transfer.config(&transfer.src.state, &transfer.src.repo, ALLOW);
    for range in ["HEAD^..HEAD^", "main..main", "HEAD^..--all"] {
        assert_code(
            &transfer.run(&[
                "create",
                "example",
                "--range",
                range,
                "--out",
                "change.bundle",
            ]),
            "BAD_FORMAT",
        );
        assert!(!transfer.bundle().exists());
    }
    let created = transfer.create();
    assert_code(&created, "OK");
    let existing = fs::read(transfer.bundle()).unwrap();
    assert_code(&transfer.create(), "BAD_FORMAT");
    assert_eq!(fs::read(transfer.bundle()).unwrap(), existing);
    assert_eq!(created["heads"].as_array().unwrap().len(), 1);
}

#[test]
fn matching_digest_does_not_make_a_malformed_bundle_valid() {
    let transfer = Transfer::new();
    fs::write(transfer.bundle(), b"example").unwrap();
    transfer.write_digest();
    assert_eq!(transfer.verify(ALLOW)["code"], json!("BAD_FORMAT"));
}

#[test]
fn handoff_refuses_symlinks_to_files_and_subdirectories() {
    let transfer = Transfer::new();
    let outside = transfer.src.root.path().join("outside");
    fs::create_dir(&outside).unwrap();
    symlink(&outside, transfer.handoff.join("link")).unwrap();
    transfer.config(&transfer.src.state, &transfer.src.repo, ALLOW);
    assert_code(
        &transfer.run(&[
            "create",
            "example",
            "--range",
            "HEAD^..main",
            "--out",
            "link/new.bundle",
        ]),
        "BAD_FORMAT",
    );
    assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);

    assert_code(&transfer.create(), "OK");
    fs::rename(transfer.bundle(), outside.join("copy")).unwrap();
    symlink(outside.join("copy"), transfer.bundle()).unwrap();
    assert_code(&transfer.verify(ALLOW), "BAD_FORMAT");
}

#[test]
fn annotated_tag_handoff_keeps_the_tag_object_id() {
    let transfer = Transfer::new();
    git(&transfer.src.repo, ["tag", "-a", "demo", "-m", "demo"]);
    let tag = git(&transfer.src.repo, ["rev-parse", "refs/tags/demo"]);
    transfer.config(&transfer.src.state, &transfer.src.repo, ALLOW);
    let result = transfer.run(&[
        "create",
        "example",
        "--range",
        "HEAD^..refs/tags/demo",
        "--out",
        "change.bundle",
    ]);
    assert_code(&result, "OK");
    assert_eq!(
        result["heads"],
        json!([{"oid":tag.trim(), "name":"refs/tags/demo"}])
    );
    assert_code(&transfer.verify(ALLOW), "OK");
}

#[test]
fn unmonitored_bundle_refs_are_refused() {
    let transfer = Transfer::new();
    for odd in ["refs/notes/fixture", "refs/replace/fixture"] {
        git(&transfer.src.repo, ["update-ref", odd, "HEAD"]);
        git(
            &transfer.src.repo,
            [
                "bundle",
                "create",
                transfer.bundle().to_str().unwrap(),
                "refs/heads/main",
                odd,
                "^HEAD^",
            ],
        );
        transfer.write_digest();
        let result = transfer.verify(ALLOW);
        assert_code(&result, "BAD_FORMAT");
        assert!(!git(&transfer.dst, ["show-ref"]).contains(odd));
    }

    // HEAD is also not a monitored branch/tag ref and must be rejected.
    git(
        &transfer.src.repo,
        [
            "bundle",
            "create",
            transfer.bundle().to_str().unwrap(),
            "HEAD",
            "refs/heads/main",
            "^HEAD^",
        ],
    );
    transfer.write_digest();
    assert_code(&transfer.verify(ALLOW), "BAD_FORMAT");
}
