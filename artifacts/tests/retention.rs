use std::fs;
use std::io;
use std::os::unix::fs::DirBuilderExt;
use std::path::PathBuf;

use oxidepm_adapter_artifacts::{manifest, protect::Reply};
use oxidepm_adapter_proto::messages::ActorView;
use serde_json::json;

struct Fixture {
    _dir: tempfile::TempDir,
    root: PathBuf,
    state: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("project");
        let state = dir.path().join("state");
        fs::create_dir(&root).unwrap();
        fs::DirBuilder::new().mode(0o700).create(&state).unwrap();
        let fx = Self {
            _dir: dir,
            root,
            state,
        };
        fx.run("human", false, &["root", "add", "project"]).unwrap();
        fx
    }

    fn run(&self, class: &str, dry_run: bool, command: &[&str]) -> io::Result<Reply> {
        let actor = ActorView {
            class: class.into(),
            label: "operator".into(),
        };
        let mut args = command.to_vec();
        if command[0] != "root" {
            args.extend(["--root", "project"]);
        }
        manifest::execute(&self.state, &self.root, &actor, dry_run, &args)
    }
}

#[test]
fn retention_rules_are_private_and_can_be_replaced_or_removed() {
    use std::os::unix::fs::PermissionsExt;

    let fx = Fixture::new();
    let file = fx.state.join("manifests/project/retention.toml");
    assert_eq!(
        fx.run("human", false, &["retention", "list"]).unwrap().data["rules"],
        json!([])
    );
    fx.run(
        "human",
        true,
        &["retention", "set", "cache", "--min-age-days", "10"],
    )
    .unwrap();
    assert!(!file.exists());
    fx.run(
        "human",
        false,
        &["retention", "set", "cache", "--min-age-days", "10"],
    )
    .unwrap();
    assert_eq!(
        fs::metadata(&file).unwrap().permissions().mode() & 0o777,
        0o600
    );
    fx.run(
        "human",
        false,
        &[
            "retention",
            "set",
            "cache",
            "--min-age-days",
            "3650",
            "--keep-last",
            "1000",
            "--kind",
            "build",
        ],
    )
    .unwrap();
    assert_eq!(
        fx.run("human", false, &["retention", "list"]).unwrap().data["rules"],
        json!([{"class": "cache", "min_age_days": 3650, "keep_last": 1000, "kind": "build"}])
    );
    fx.run("human", true, &["retention", "remove", "cache"])
        .unwrap();
    assert_eq!(
        fx.run("human", false, &["retention", "list"]).unwrap().data["rules"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    fx.run("human", false, &["retention", "remove", "cache"])
        .unwrap();
    assert_eq!(
        fx.run("human", false, &["retention", "list"]).unwrap().data["rules"],
        json!([])
    );
}

#[test]
fn retention_rule_changes_require_a_human_and_validate_bounds() {
    let fx = Fixture::new();
    for command in [
        &["retention", "list"][..],
        &["retention", "set", "cache", "--min-age-days", "1"][..],
        &["retention", "remove", "cache"][..],
    ] {
        assert_eq!(
            fx.run("ai", false, command).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
    }
    for (flag, value) in [
        ("--min-age-days", "0"),
        ("--min-age-days", "3651"),
        ("--keep-last", "1001"),
        ("--kind", "unknown"),
    ] {
        let mut command = vec!["retention", "set", "cache"];
        if flag != "--min-age-days" {
            command.extend(["--min-age-days", "1"]);
        }
        command.extend([flag, value]);
        assert_eq!(
            fx.run("human", false, &command).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
    }
    for n in 0..32 {
        fx.run(
            "human",
            false,
            &[
                "retention",
                "set",
                &format!("class-{n}"),
                "--min-age-days",
                "1",
            ],
        )
        .unwrap();
    }
    let error = fx
        .run(
            "human",
            false,
            &["retention", "set", "extra", "--min-age-days", "1"],
        )
        .unwrap_err();
    assert!(error.to_string().contains("32"), "{error}");
    assert_eq!(
        fx.run("human", false, &["retention", "list"]).unwrap().data["rules"]
            .as_array()
            .unwrap()
            .len(),
        32
    );
}

#[path = "common/history.rs"]
mod history;

use oxidepm_adapter_artifacts::{protect, store::Store};
use oxidepm_adapter_ledger::journal::hash;

#[test]
fn prune_defaults_to_a_preview_and_omits_protected_artifacts() {
    let fx = Fixture::new();
    for (path, options) in [
        ("free", &[][..]),
        ("marked", &["--protected"][..]),
        ("protected-path", &[][..]),
        ("player", &["--proof", "player-seen"][..]),
        ("owner", &["--proof", "owner-seen"][..]),
    ] {
        fs::write(fx.root.join(path), b"fixture").unwrap();
        let mut command = vec!["add", path, "--class", "cache"];
        command.extend_from_slice(options);
        fx.run("human", false, &command).unwrap();
    }
    let root_state = fx.state.join("manifests/project");
    history::age_manifest(&root_state);
    let actor = ActorView {
        class: "human".into(),
        label: "operator".into(),
    };
    let absolute = fx.root.join("protected-path");
    protect::add(
        &Store::open(&fx.state),
        &actor,
        false,
        &[absolute.to_str().unwrap(), "--reason", "keep"],
    )
    .unwrap();
    fx.run(
        "human",
        false,
        &["retention", "set", "cache", "--min-age-days", "1"],
    )
    .unwrap();
    let before = history::tree_checksum(fx._dir.path());
    let reply = fx.run("human", false, &["prune"]).unwrap();
    assert_eq!(reply.data["dry_run"], true);
    assert_eq!(reply.data["entries"].as_array().unwrap().len(), 1);
    assert_eq!(reply.data["entries"][0]["path"], "free");
    assert_eq!(reply.data["entries"][0]["size"], 7);
    assert_eq!(reply.data["entries"][0]["rule"], "cache");
    assert!(reply.data["entries"][0]["age_days"].as_u64().unwrap() > 1);
    assert_eq!(reply.data["total"], json!({"files": 1, "bytes": 7}));
    assert_eq!(reply.data["classes"]["cache"], reply.data["total"]);
    assert!(reply.text.contains("7 bytes"), "{}", reply.text);
    assert_eq!(before, history::tree_checksum(fx._dir.path()));
    assert_eq!(
        fx.run("human", true, &["prune", "plan"]).unwrap().data["entries"],
        reply.data["entries"],
    );
    assert_eq!(before, history::tree_checksum(fx._dir.path()));

    let plan = fx.run("human", false, &["prune", "plan"]).unwrap();
    let id = plan.data["plan_id"].as_str().unwrap();
    let path = root_state.join("plans").join(format!("{id}.json"));
    let bytes = fs::read(path).unwrap();
    assert_eq!(id, format!("p-{}", &hash(&bytes)[..12]));
    let saved: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(saved["root"], "project");
    assert_eq!(saved["canonical_root"], fx.root.to_str().unwrap());
    assert_eq!(saved["entries"].as_array().unwrap().len(), 1);
    let entry = &saved["entries"][0];
    assert_eq!(entry["path"], "free");
    assert_eq!(entry["sha256"], hash(b"fixture"));
    assert_eq!(entry["size"], 7);
    assert!(entry["dev"].is_u64() && entry["ino"].is_u64());
    assert!(entry["mtime"].is_i64());
}

#[test]
fn the_adapter_refuses_nonhuman_prune_requests_applies_and_restores() {
    let fx = Fixture::new();
    for args in [
        &["prune", "request", "p-000000000000"][..],
        &[
            "prune",
            "apply",
            "p-000000000000",
            "apr_00000000000000000000000000000000",
        ][..],
        &["restore", "p-000000000000"][..],
    ] {
        let error = fx.run("ai", false, args).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied, "{error}");
    }
}
