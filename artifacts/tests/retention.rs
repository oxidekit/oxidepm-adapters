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
