#[path = "common/history.rs"]
mod history;
#[path = "common/service.rs"]
mod service;

use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::PathBuf;

use oxidepm_adapter_ledger::journal::hash;
use oxidepm_runtime_testkit::{Env, Run};
use serde_json::{json, Value};
use service::{approve, invoke, result, setup};

struct Fixture {
    env: Env,
    root: PathBuf,
    state: PathBuf,
}

impl Fixture {
    fn new() -> Option<Self> {
        let env = setup()?;
        let root = env.project();
        let state = env.adapter_state_dir("artifacts").join("manifests/project");
        let fx = Self { env, root, state };
        result(fx.run(&[], &["root", "add", "project"]));
        result(fx.run(&[], &["retention", "set", "cache", "--min-age-days", "1"]));
        Some(fx)
    }

    fn run(&self, options: &[&str], command: &[&str]) -> Run {
        let mut args = command.to_vec();
        if command[0] != "root" && command[0] != "protect" {
            args.extend(["--root", "project"]);
        }
        invoke(&self.env, options, &args)
    }

    fn add(&self, path: &str, bytes: &[u8]) {
        let file = self.root.join(path);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, bytes).unwrap();
        result(self.run(&[], &["add", path, "--class", "cache"]));
    }

    fn plan(&self) -> String {
        history::age_manifest(&self.state);
        result(self.run(&[], &["prune", "plan"]))["plan_id"]
            .as_str()
            .unwrap()
            .into()
    }

    fn approval(&self, plan: &str) -> String {
        let approval = result(self.run(&[], &["prune", "request", plan]))["approval"].clone();
        let bytes = fs::read(self.state.join("plans").join(format!("{plan}.json"))).unwrap();
        assert_eq!(approval["subject_sha256"], hash(&bytes));
        assert_eq!(approval["requester"], "adapter:artifacts");
        assert_eq!(approval["kind"], "artifacts.prune");
        let id = approval["id"].as_str().unwrap();
        approve(&self.env, id);
        id.into()
    }

    fn apply(&self, plan: &str, approval: &str) -> Run {
        self.run(&[], &["prune", "apply", plan, approval])
    }

    fn approval_state(&self, id: &str) -> Value {
        self.env.rpc(json!({"type": "approval.show", "id": id}))["approval"]["state"].clone()
    }

    fn quarantine(&self, plan: &str, path: &str) -> PathBuf {
        self.root.join(".oxidepm-quarantine").join(plan).join(path)
    }
}

fn refused(run: Run, message: &str) {
    assert_ne!(run.code, 0, "{}", run.all());
    assert!(run.all().contains(message), "{}", run.all());
}

#[test]
fn apply_requires_an_approval_bound_to_the_plan_and_uses_it_once() {
    let Some(fx) = Fixture::new() else { return };
    fx.add("old", b"bytes");
    let first = fx.plan();
    refused(fx.run(&[], &["prune", "apply", &first]), "approval");
    let approval = fx.approval(&first);

    result(fx.run(&[], &["remove", "old"]));
    fx.add("new", b"bytes");
    let second = fx.plan();
    refused(fx.apply(&second, &approval), "action does not match");
    assert_eq!(fx.approval_state(&approval), "approved");
    assert_eq!(fs::read(fx.root.join("new")).unwrap(), b"bytes");

    let approved = fx.approval(&second);
    let before = history::tree_checksum(&fx.state);
    let preview = result(fx.run(&["--dry-run"], &["prune", "apply", &second, &approved]));
    assert_eq!(preview["dry_run"], true);
    assert_eq!(preview["moved"], 0);
    assert_eq!(preview["would_move"], 1);
    assert_eq!(before, history::tree_checksum(&fx.state));
    assert_eq!(fx.approval_state(&approved), "approved");
    assert!(!fx.root.join(".oxidepm-quarantine").exists());

    assert_eq!(result(fx.apply(&second, &approved))["moved"], 1);
    refused(fx.apply(&second, &approved), "approval is consumed");
    assert_eq!(fs::read(fx.quarantine(&second, "new")).unwrap(), b"bytes");
}

#[test]
fn a_path_protected_after_planning_refuses_the_whole_plan() {
    let Some(fx) = Fixture::new() else { return };
    fx.add("a-free", b"free");
    fx.add("z-keep", b"kept");
    let plan = fx.plan();
    let approval = fx.approval(&plan);
    let path = fx.root.join("z-keep");
    result(fx.run(
        &[],
        &["protect", "add", path.to_str().unwrap(), "--reason", "keep"],
    ));
    let before = history::tree_checksum(&fx.root);
    refused(fx.apply(&plan, &approval), "protected");
    assert_eq!(fx.approval_state(&approval), "consumed");
    assert_eq!(before, history::tree_checksum(&fx.root));
    assert!(!fx.state.join("quarantine.jsonl").exists());
}

#[test]
fn apply_skips_changed_replaced_shared_and_missing_files() {
    let Some(fx) = Fixture::new() else { return };
    for path in ["changed", "link", "shared", "missing", "replace", "stable"] {
        fx.add(path, b"data");
    }
    let plan = fx.plan();
    let approval = fx.approval(&plan);
    let outside = fx.env.dir.path().join("outside");
    fs::write(&outside, b"data").unwrap();
    fs::rename(fx.root.join("link"), fx.root.join("saved-link")).unwrap();
    symlink(&outside, fx.root.join("link")).unwrap();
    let changed = fs::OpenOptions::new()
        .write(true)
        .open(fx.root.join("changed"))
        .unwrap();
    let mtime = changed.metadata().unwrap().modified().unwrap();
    fs::write(fx.root.join("changed"), b"edit").unwrap();
    changed
        .set_times(fs::FileTimes::new().set_modified(mtime))
        .unwrap();
    fs::hard_link(fx.root.join("shared"), fx.root.join("shared-copy")).unwrap();
    fs::rename(fx.root.join("missing"), fx.root.join("saved-missing")).unwrap();
    fs::rename(fx.root.join("replace"), fx.root.join("saved-replace")).unwrap();
    fs::write(fx.root.join("replace"), b"data").unwrap();

    let reply = result(fx.apply(&plan, &approval));
    assert_eq!(reply["moved"], 1);
    assert_eq!(
        reply["skipped"],
        json!([
            {"path":"changed","reason":"changed"},
            {"path":"link","reason":"replaced"},
            {"path":"missing","reason":"missing"},
            {"path":"replace","reason":"replaced"},
            {"path":"shared","reason":"shared"},
        ])
    );
    assert_eq!(fs::read(&outside).unwrap(), b"data");
    assert_eq!(fs::read_link(fx.root.join("link")).unwrap(), outside);
    assert_eq!(fs::read(fx.quarantine(&plan, "stable")).unwrap(), b"data");
}

#[test]
fn a_changed_plan_digest_and_an_invalid_plan_path_are_refused() {
    let Some(fx) = Fixture::new() else { return };
    fx.add("file", b"data");
    let plan = fx.plan();
    let approval = fx.approval(&plan);
    let original = fx.state.join("plans").join(format!("{plan}.json"));
    let mut body: Value = serde_json::from_slice(&fs::read(&original).unwrap()).unwrap();
    let outside = fx.env.dir.path().join("outside");
    fs::write(&outside, b"data").unwrap();
    for path in ["../outside", outside.to_str().unwrap()] {
        let mut entry = body["entries"][0].clone();
        entry["path"] = json!(path);
        body["entries"].as_array_mut().unwrap().push(entry);
        let bytes = serde_json::to_vec(&body).unwrap();
        fs::write(&original, &bytes).unwrap();
        refused(fx.apply(&plan, &approval), "digest");

        let edited_id = format!("p-{}", &hash(&bytes)[..12]);
        let edited_path = fx.state.join("plans").join(format!("{edited_id}.json"));
        fs::write(&edited_path, bytes).unwrap();
        fs::set_permissions(edited_path, fs::Permissions::from_mode(0o600)).unwrap();
        refused(fx.apply(&edited_id, &approval), "path");
        body["entries"].as_array_mut().unwrap().pop();
    }
    assert_eq!(fx.approval_state(&approval), "approved");
    assert_eq!(fs::read(fx.root.join("file")).unwrap(), b"data");
    assert_eq!(fs::read(outside).unwrap(), b"data");
}

#[test]
fn quarantine_and_restore_preserve_bytes_and_never_overwrite() {
    let Some(fx) = Fixture::new() else { return };
    let bytes = b"\0artifact\xff\n";
    fx.add("out/existing", bytes);
    fx.add("out/other", b"other");
    let plan = fx.plan();
    let approved = fx.approval(&plan);
    let first = result(fx.apply(&plan, &approved));
    assert_eq!(first["moved"], 2);
    assert_eq!(
        fs::read(fx.quarantine(&plan, "out/existing")).unwrap(),
        bytes
    );
    assert!(!fx.root.join("out/existing").exists());
    let listing = result(fx.run(&[], &["quarantine", "list"]));
    assert_eq!(listing["plans"][0]["plan_id"], plan);
    assert_eq!(listing["plans"][0]["files"], 2);
    assert_eq!(listing["plans"][0]["bytes"], bytes.len() + 5);
    let log = fs::read_to_string(fx.state.join("manifest.jsonl")).unwrap();
    assert!(log.contains(&format!("\"note\":\"quarantined {plan}\"")));

    fs::write(fx.root.join("out/existing"), b"destination").unwrap();
    let restore = result(fx.run(&[], &["restore", &plan]));
    assert_eq!(restore["restored"], 1);
    assert_eq!(
        restore["skipped"],
        json!([{"path":"out/existing","reason":"destination exists"}])
    );
    assert_eq!(
        fs::read(fx.root.join("out/existing")).unwrap(),
        b"destination"
    );
    assert_eq!(fs::read(fx.root.join("out/other")).unwrap(), b"other");

    fs::rename(
        fx.root.join("out/existing"),
        fx.root.join("out/destination"),
    )
    .unwrap();
    assert_eq!(
        result(fx.run(&[], &["restore", &plan, "out/existing"]))["restored"],
        1
    );
    assert_eq!(fs::read(fx.root.join("out/existing")).unwrap(), bytes);
    assert_eq!(
        result(fx.run(&[], &["show", "out/existing"]))["row"]["sha256"],
        hash(bytes),
    );
    assert_eq!(
        result(fx.run(&[], &["quarantine", "list"]))["plans"],
        json!([])
    );
}

#[test]
fn quarantine_restore_refuses_changed_bytes() {
    let Some(fx) = Fixture::new() else { return };
    fx.add("output", b"original");
    let plan = fx.plan();
    let approval = fx.approval(&plan);
    assert_eq!(result(fx.apply(&plan, &approval))["moved"], 1);
    fs::write(fx.quarantine(&plan, "output"), b"modified").unwrap();
    let restore = result(fx.run(&[], &["restore", &plan, "output"]));
    assert_eq!(restore["restored"], 0);
    assert_eq!(
        restore["skipped"],
        json!([{"path":"output","reason":"changed"}])
    );
    assert!(!fx.root.join("output").exists());
}

#[test]
fn an_interrupted_quarantine_move_is_recorded_before_restore() {
    use std::os::unix::fs::DirBuilderExt;

    let Some(fx) = Fixture::new() else { return };
    fx.add("file", b"artifact");
    let plan = fx.plan();
    let row = result(fx.run(&[], &["show", "file"]))["row"].clone();
    let saved: Value = serde_json::from_slice(
        &fs::read(fx.state.join("plans").join(format!("{plan}.json"))).unwrap(),
    )
    .unwrap();
    let entry = &saved["entries"][0];
    let intent = json!({
        "action": "move",
        "file": {
            "plan_id": plan, "row": row, "dev": entry["dev"], "ino": entry["ino"],
            "moved_at": saved["created"],
        },
    });
    let staged = fx.state.join("quarantine.intent");
    fs::write(&staged, serde_json::to_vec(&intent).unwrap()).unwrap();
    fs::set_permissions(&staged, fs::Permissions::from_mode(0o600)).unwrap();
    let moved = fx.quarantine(&plan, "file");
    fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(moved.parent().unwrap())
        .unwrap();
    fs::rename(fx.root.join("file"), &moved).unwrap();

    refused(fx.run(&[], &["head"]), "interrupted quarantine operation");
    assert_eq!(
        result(fx.run(&[], &["restore", &plan, "file"]))["restored"],
        1
    );
    assert_eq!(fs::read(fx.root.join("file")).unwrap(), b"artifact");
    assert!(!moved.exists());
    assert!(!staged.exists());
    assert_eq!(result(fx.run(&[], &["show", "file"]))["row"], row);
    assert_eq!(result(fx.run(&[], &["head"]))["records"], 3);
    assert_eq!(
        fs::read_to_string(fx.state.join("quarantine.jsonl"))
            .unwrap()
            .lines()
            .count(),
        2
    );
}

#[test]
fn quarantine_skips_a_link_in_place_of_its_directory() {
    let Some(fx) = Fixture::new() else { return };
    fx.add("file", b"artifact");
    let plan = fx.plan();
    let approval = fx.approval(&plan);
    let outside = fx.env.dir.path().join("outside");
    fs::create_dir(&outside).unwrap();
    symlink(&outside, fx.root.join(".oxidepm-quarantine")).unwrap();

    let reply = result(fx.apply(&plan, &approval));
    assert_eq!(reply["moved"], 0);
    assert_eq!(
        reply["skipped"],
        json!([{"path":"file","reason":"replaced"}])
    );
    assert_eq!(fs::read(fx.root.join("file")).unwrap(), b"artifact");
    assert_eq!(fs::read_dir(outside).unwrap().count(), 0);
}
