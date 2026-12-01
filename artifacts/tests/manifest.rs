use std::fs;
use std::io;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};

use oxidepm_adapter_artifacts::{manifest, protect::Reply};
use oxidepm_adapter_proto::messages::ActorView;
use serde_json::json;

struct Fixture {
    dir: tempfile::TempDir,
    root: PathBuf,
    state: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("project");
        let state = dir.path().join("state");
        fs::create_dir(&root).unwrap();
        fs::create_dir(&state).unwrap();
        fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
        Self { dir, root, state }
    }

    fn run(&self, args: &[&str]) -> io::Result<Reply> {
        self.invoke(&self.root, "human", false, args)
    }

    fn invoke(&self, cwd: &Path, class: &str, dry_run: bool, args: &[&str]) -> io::Result<Reply> {
        let actor = ActorView {
            class: class.into(),
            label: "operator".into(),
        };
        manifest::execute(&self.state, cwd, &actor, dry_run, args)
    }

    fn bind(&self) {
        self.run(&["root", "add", "project"]).unwrap();
    }
}

#[test]
fn roots_bind_the_canonical_working_directory_once() {
    let fx = Fixture::new();
    let link = fx.dir.path().join("project-link");
    symlink(&fx.root, &link).unwrap();
    let preview = fx
        .invoke(&link, "human", true, &["root", "add", "project"])
        .unwrap();
    assert_eq!(preview.data["dry_run"], true);
    assert!(!fx.state.join("manifests").exists());

    fx.invoke(&link, "human", false, &["root", "add", "project"])
        .unwrap();
    let listed = fx.run(&["root", "list"]).unwrap();
    assert_eq!(
        listed.data,
        json!({"roots": [{"name": "project", "path": fx.root.canonicalize().unwrap()}]})
    );
    assert!(fx.run(&["root", "add", "other"]).is_err());
    assert!(fx.run(&["root", "add", "project"]).is_err());
    for path in ["manifests", "manifests/project"] {
        let dir = fs::metadata(fx.state.join(path)).unwrap();
        assert_eq!(dir.permissions().mode() & 0o777, 0o700);
    }
    for path in ["manifests/roots.json", "manifests/project/manifest.lock"] {
        let file = fs::metadata(fx.state.join(path)).unwrap();
        assert_eq!(file.permissions().mode() & 0o777, 0o600);
    }
}

#[test]
fn roots_require_a_human_and_a_valid_name() {
    let fx = Fixture::new();
    let denied = fx
        .invoke(&fx.root, "ai", false, &["root", "add", "project"])
        .unwrap_err();
    assert_eq!(denied.kind(), io::ErrorKind::PermissionDenied);
    for name in ["", ".", "..", "a/b", "-root", "a b", &"x".repeat(65)] {
        assert_eq!(
            fx.run(&["root", "add", name]).unwrap_err().kind(),
            io::ErrorKind::InvalidInput,
            "{name:?}"
        );
    }
    assert!(!fx.state.join("manifests").exists());
}

#[test]
fn roots_refuse_a_thirty_third_binding() {
    let fx = Fixture::new();
    for n in 0..32 {
        let cwd = fx.root.join(format!("dir-{n}"));
        fs::create_dir(&cwd).unwrap();
        fx.invoke(&cwd, "human", false, &["root", "add", &format!("r{n}")])
            .unwrap();
    }
    let error = fx.run(&["root", "add", "overflow"]).unwrap_err();
    assert!(error.to_string().contains("32 roots"), "{error}");
    assert_eq!(
        fx.run(&["root", "list"]).unwrap().data["roots"]
            .as_array()
            .unwrap()
            .len(),
        32
    );
}

#[test]
fn root_storage_refuses_symbolic_links() {
    let fx = Fixture::new();
    fs::create_dir(fx.root.join("unrelated")).unwrap();
    symlink(fx.root.join("unrelated"), fx.state.join("manifests")).unwrap();
    assert!(fx.run(&["root", "list"]).is_err());
    assert!(fx.run(&["root", "add", "project"]).is_err());
    assert_eq!(fs::read_dir(fx.root.join("unrelated")).unwrap().count(), 0);

    fs::remove_file(fx.state.join("manifests")).unwrap();
    fx.bind();
    let roots = fx.state.join("manifests/roots.json");
    fs::rename(&roots, fx.root.join("saved-roots")).unwrap();
    symlink(fx.root.join("saved-roots"), roots).unwrap();
    assert!(fx.run(&["root", "list"]).is_err());
}

#[test]
fn head_exposes_a_ledger_evidence_link() {
    let fx = Fixture::new();
    fx.bind();
    let reply = fx.run(&["head", "--root", "project"]).unwrap();
    let empty_hash = oxidepm_adapter_ledger::journal::hash(b"");
    assert_eq!(reply.data["records"], 0);
    assert_eq!(reply.data["sha256"], empty_hash);
    assert_eq!(reply.data["evidence"]["ref"], "project/e3b0c44298fc");
    let link: oxidepm_adapter_ledger::evidence::EvidenceLink =
        serde_json::from_value(reply.data["evidence"].clone()).unwrap();
    assert_eq!(link.checksum, Some(empty_hash));
}

#[test]
fn commands_require_a_working_directory_inside_the_root() {
    let fx = Fixture::new();
    fx.bind();
    let another = fx.dir.path().join("project-other");
    fs::create_dir(&another).unwrap();
    let error = fx
        .invoke(&another, "human", false, &["head", "--root", "project"])
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    assert_eq!(error.to_string(), "run this from inside the root");
}

#[test]
fn chain_refuses_an_oversized_record() {
    let fx = Fixture::new();
    fx.bind();
    let file = fx.state.join("manifests/project/manifest.jsonl");
    fs::write(&file, vec![b' '; 64 * 1024 + 1]).unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
    let error = fx.run(&["head", "--root", "project"]).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert_eq!(error.to_string(), "manifest line 1: record too large");
}
