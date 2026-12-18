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

#[test]
fn add_hashes_from_the_working_directory_and_records_root_relative_paths() {
    let fx = Fixture::new();
    fx.bind();
    let cwd = fx.root.join("logs");
    fs::create_dir(&cwd).unwrap();
    fs::write(cwd.join("run.log"), b"abc").unwrap();
    let added = fx
        .invoke(
            &cwd,
            "human",
            false,
            &["add", "--root", "project", "./run.log", "--kind", "log"],
        )
        .unwrap();
    assert_eq!(added.data["changes"][0]["path"], "logs/run.log");
    assert_eq!(
        added.data["changes"][0]["sha256"],
        oxidepm_adapter_ledger::journal::hash(b"abc")
    );
    assert_eq!(added.data["changes"][0]["size"], 3);
    assert_eq!(
        fx.run(&["head", "--root", "project"]).unwrap().data["records"],
        1
    );
}

#[test]
fn add_previews_and_requires_an_explicit_update_for_changed_bytes() {
    let fx = Fixture::new();
    fx.bind();
    let path = fx.root.join("file");
    fs::write(&path, b"one").unwrap();
    let args = ["add", "--root", "project", "file"];
    let preview = fx.invoke(&fx.root, "human", true, &args).unwrap();
    assert_eq!(preview.data["dry_run"], true);
    assert_eq!(preview.data["changes"][0]["op"], "add");
    assert!(!fx.state.join("manifests/project/manifest.jsonl").exists());
    fx.run(&args).unwrap();
    assert_eq!(fx.run(&args).unwrap().data["changes"][0]["op"], "unchanged");
    fs::write(&path, b"two").unwrap();
    assert!(fx.run(&args).unwrap_err().to_string().contains("--update"));
    let update = fx
        .run(&["add", "--root", "project", "--update", "file"])
        .unwrap();
    assert_eq!(update.data["changes"][0]["op"], "update");
    assert_eq!(
        fx.run(&["head", "--root", "project"]).unwrap().data["records"],
        2
    );
}

#[test]
fn add_refuses_invalid_paths_and_nonregular_files_without_recording_any_row() {
    let fx = Fixture::new();
    fx.bind();
    let outside = fx.dir.path().join("outside");
    fs::write(&outside, b"outside").unwrap();
    fs::write(fx.root.join("file"), b"inside").unwrap();
    fs::create_dir(fx.root.join("directory")).unwrap();
    symlink(&outside, fx.root.join("shortcut")).unwrap();
    symlink(fx.dir.path(), fx.root.join("parent")).unwrap();
    let fifo = fx.root.join("pipe");
    rustix::fs::mknodat(
        rustix::fs::CWD,
        &fifo,
        rustix::fs::FileType::Fifo,
        rustix::fs::Mode::RUSR,
        0,
    )
    .unwrap();
    let _socket = std::os::unix::net::UnixListener::bind(fx.root.join("socket")).unwrap();
    for path in [
        "../outside",
        outside.to_str().unwrap(),
        "",
        "file/",
        "a//b",
        "shortcut",
        "parent/outside",
        "directory",
        "pipe",
        "socket",
    ] {
        let error = fx
            .run(&["add", "--root", "project", "file", path])
            .unwrap_err();
        assert!(
            error.to_string().contains("a path must")
                || error.to_string().contains("not a regular file"),
            "{path:?}: {error}"
        );
    }
    assert!(!fx.state.join("manifests/project/manifest.jsonl").exists());
}

#[test]
fn add_enforces_path_count_and_length_limits() {
    let fx = Fixture::new();
    fx.bind();
    let args = ["add", "--root", "project"]
        .into_iter()
        .chain(["file"; 65])
        .collect::<Vec<_>>();
    let error = fx.run(&args).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    assert!(error.to_string().contains("64 paths"), "{error}");
    let error = fx
        .run(&["add", "--root", "project", &"x".repeat(1025)])
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    assert!(error.to_string().contains("1024 bytes"), "{error}");
}

#[test]
fn add_requires_a_human_for_seen_proof_classes() {
    let fx = Fixture::new();
    fx.bind();
    fs::write(fx.root.join("file"), b"abc").unwrap();
    for class in ["player-seen", "owner-seen"] {
        let args = ["add", "--root", "project", "--proof", class, "file"];
        assert_eq!(
            fx.invoke(&fx.root, "ai", false, &args).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
    }
    let machine = fx
        .invoke(
            &fx.root,
            "ai",
            false,
            &["add", "--root", "project", "--proof", "unit", "file"],
        )
        .unwrap();
    assert_eq!(machine.data["changes"][0]["op"], "add");
}

#[test]
fn add_reports_where_the_hashing_limit_stopped_the_call() {
    let fx = Fixture::new();
    fx.bind();
    fs::write(fx.root.join("small"), b"abc").unwrap();
    let large = fs::File::create(fx.root.join("large")).unwrap();
    large.set_len(16 * 1024 * 1024 * 1024).unwrap();
    let reply = fx
        .run(&["add", "--root", "project", "small", "large"])
        .unwrap();
    assert_ne!(reply.exit_code, 0);
    assert_eq!(reply.data["bytes_hashed"], 3);
    assert_eq!(reply.data["next_path"], "large");
    assert!(reply.text.contains("16 GiB"));
    assert_eq!(
        fx.run(&["head", "--root", "project"]).unwrap().data["records"],
        1
    );
}

#[test]
fn concurrent_writers_record_all_adds_in_one_chain() {
    let fx = Fixture::new();
    fx.bind();
    let barrier = std::sync::Barrier::new(8);
    std::thread::scope(|scope| {
        for worker in 0..8 {
            let (fx, barrier) = (&fx, &barrier);
            scope.spawn(move || {
                barrier.wait();
                for item in 0..8 {
                    let name = format!("file-{worker}-{item}");
                    fs::write(fx.root.join(&name), name.as_bytes()).unwrap();
                    fx.run(&["add", "--root", "project", &name]).unwrap();
                }
            });
        }
    });
    let head = fx.run(&["head", "--root", "project"]).unwrap();
    assert_eq!(head.data["records"], 64);
}

#[test]
fn random_paths_never_record_a_file_outside_the_root() {
    let fx = Fixture::new();
    fx.bind();
    fs::write(fx.dir.path().join("a"), b"outside").unwrap();
    fs::write(fx.root.join("a"), b"inside").unwrap();
    symlink(fx.dir.path(), fx.root.join("s")).unwrap();
    let expected = oxidepm_adapter_ledger::journal::hash(b"inside");
    let alphabet = ['a', 's', '/', '.', '-', '\\', '\0', '\n', 'é'];
    let mut seed = 43937u64;
    let mut successes = 0;
    for index in 0..1000 {
        let mut path = String::new();
        let width = index % 17;
        for _ in 0..width {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            path.push(alphabet[(seed >> 32) as usize % alphabet.len()]);
        }
        if let Ok(reply) = fx.run(&["add", "--root", "project", "--", &path]) {
            assert_eq!(reply.data["changes"][0]["path"], "a", "{path:?}");
            assert_eq!(reply.data["changes"][0]["sha256"], expected, "{path:?}");
            successes += 1;
        }
    }
    assert!(successes > 0);
    assert_eq!(
        fx.run(&["head", "--root", "project"]).unwrap().data["records"],
        1
    );
}

#[test]
fn list_pages_by_root_relative_path_and_applies_filters() {
    let fx = Fixture::new();
    fx.bind();
    let names: Vec<_> = (0..101).map(|n| format!("log-{n:03}")).collect();
    for name in &names {
        fs::write(fx.root.join(name), b"abc").unwrap();
    }
    for group in names.chunks(64) {
        let args = [
            "add", "--root", "project", "--kind", "log", "--lane", "build", "--class", "short",
            "--",
        ]
        .into_iter()
        .chain(group.iter().map(String::as_str))
        .collect::<Vec<_>>();
        fx.run(&args).unwrap();
    }
    fs::write(fx.root.join("elsewhere"), b"abc").unwrap();
    fx.run(&["add", "--root", "project", "elsewhere"]).unwrap();
    let first = fx
        .run(&[
            "list", "--root", "project", "--lane", "build", "--class", "short", "--kind", "log",
        ])
        .unwrap();
    let rows = first.data["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 100);
    assert_eq!(rows[0]["path"], "log-000");
    assert_eq!(first.data["next_after"], "log-099");
    assert!(first.text.contains("log-099"));
    let next = fx
        .run(&[
            "list", "--root", "project", "--kind", "log", "--after", "log-099",
        ])
        .unwrap();
    assert_eq!(next.data["rows"].as_array().unwrap().len(), 1);
    assert_eq!(next.data["rows"][0]["path"], "log-100");
    assert_eq!(next.data["next_after"], json!(null));
}

#[test]
fn show_and_remove_use_the_working_directory_without_touching_the_file() {
    let fx = Fixture::new();
    fx.bind();
    let cwd = fx.root.join("sub");
    fs::create_dir(&cwd).unwrap();
    let path = cwd.join("report");
    fs::write(&path, b"abc").unwrap();
    fx.run(&[
        "add",
        "--root",
        "project",
        "--kind",
        "report",
        "--protected",
        "--note",
        "release output",
        "sub/report",
    ])
    .unwrap();
    let view = fx
        .invoke(
            &cwd,
            "human",
            false,
            &["show", "--root", "project", "report"],
        )
        .unwrap();
    assert_eq!(view.data["row"]["path"], "sub/report");
    assert_eq!(view.data["row"]["protected"], true);
    assert_eq!(view.data["row"]["note"], "release output");

    let remove = ["remove", "--root", "project", "report"];
    let preview = fx.invoke(&cwd, "human", true, &remove).unwrap();
    assert_eq!(preview.data["dry_run"], true);
    assert!(fx.run(&["show", "--root", "project", "sub/report"]).is_ok());
    let removed = fx.invoke(&cwd, "human", false, &remove).unwrap();
    assert_eq!(removed.data["row"], view.data["row"]);
    assert_eq!(fs::read(&path).unwrap(), b"abc");
    assert!(fx
        .run(&["show", "--root", "project", "sub/report"])
        .is_err());
    assert_eq!(
        fx.run(&["list", "--root", "project"]).unwrap().data["rows"],
        json!([])
    );
    assert_eq!(
        fx.run(&["head", "--root", "project"]).unwrap().data["records"],
        2
    );
    let journal = fs::read_to_string(fx.state.join("manifests/project/manifest.jsonl")).unwrap();
    let last: serde_json::Value = serde_json::from_str(journal.lines().last().unwrap()).unwrap();
    assert_eq!(last["entry"]["op"], "remove");
    assert_eq!(last["entry"]["row"], view.data["row"]);
}

#[test]
fn update_keeps_the_original_creation_time_and_protection() {
    let fx = Fixture::new();
    fx.bind();
    fs::write(fx.root.join("report"), b"abc").unwrap();
    fx.run(&["add", "--root", "project", "--protected", "report"])
        .unwrap();
    let show = ["show", "--root", "project", "report"];
    let old = fx.run(&show).unwrap();
    fs::write(fx.root.join("report"), b"xyz").unwrap();
    fx.run(&[
        "add",
        "--root",
        "project",
        "--update",
        "--proof",
        "integration",
        "report",
    ])
    .unwrap();
    let updated = fx.run(&show).unwrap();
    assert_eq!(updated.data["row"]["created"], old.data["row"]["created"]);
    assert_eq!(updated.data["row"]["protected"], true);
    assert_eq!(updated.data["row"]["proof_class"], "integration");
}

#[test]
fn verify_classifies_changes_and_never_writes_manifest_state() {
    let fx = Fixture::new();
    fx.bind();
    let paths = ["deleted", "edited", "linked", "matching", "shortened"];
    for path in paths {
        fs::write(fx.root.join(path), b"abc").unwrap();
    }
    let args = ["add", "--root", "project"]
        .into_iter()
        .chain(paths)
        .collect::<Vec<_>>();
    fx.run(&args).unwrap();

    let verify = ["verify", "--root", "project"];
    let clean = fx.run(&verify).unwrap();
    assert_eq!(clean.exit_code, 0);
    assert_eq!(clean.data["checked"], 5);
    assert_eq!(clean.data["matched"], 5);
    let state = fx.state.join("manifests/project");
    let journal = fs::read(state.join("manifest.jsonl")).unwrap();
    let head = fs::read(state.join("manifest.head")).unwrap();
    fs::remove_file(fx.root.join("deleted")).unwrap();
    fs::write(fx.root.join("edited"), b"xbc").unwrap();
    fs::write(fx.root.join("shortened"), b"ab").unwrap();
    fs::remove_file(fx.root.join("linked")).unwrap();
    fs::write(fx.dir.path().join("outside"), b"abc").unwrap();
    symlink(fx.dir.path().join("outside"), fx.root.join("linked")).unwrap();

    let reply = fx.run(&verify).unwrap();
    assert_eq!(reply.exit_code, 4);
    assert_eq!(reply.data["complete"], true);
    assert_eq!(reply.data["checked"], 5);
    assert_eq!(reply.data["matched"], 1);
    assert_eq!(reply.data["mismatch_count"], 4);
    assert_eq!(
        reply.data["mismatches"],
        json!([
            {"path": "deleted", "status": "missing"},
            {"path": "edited", "status": "hash_changed"},
            {"path": "linked", "status": "not_regular"},
            {"path": "shortened", "status": "size_changed"},
        ])
    );
    assert_eq!(fs::read(state.join("manifest.jsonl")).unwrap(), journal);
    assert_eq!(fs::read(state.join("manifest.head")).unwrap(), head);
    assert!(!state.join("manifest.pending").exists());
}

#[test]
fn verify_reports_the_first_edited_or_missing_record() {
    let fx = Fixture::new();
    fx.bind();
    for path in ["first", "second", "third"] {
        fs::write(fx.root.join(path), path).unwrap();
        fx.run(&["add", "--root", "project", path]).unwrap();
    }
    let journal = fx.state.join("manifests/project/manifest.jsonl");
    let original = fs::read_to_string(&journal).unwrap();
    let verify = ["verify", "--root", "project"];
    for (edited, line) in [
        (
            original.replace("\"path\":\"second\"", "\"path\":\"other\""),
            2,
        ),
        (
            original.lines().take(2).collect::<Vec<_>>().join("\n") + "\n",
            3,
        ),
    ] {
        fs::write(&journal, &edited).unwrap();
        let reply = fx.run(&verify).unwrap();
        assert_eq!(reply.exit_code, 4);
        assert!(reply.data["chain_error"]
            .as_str()
            .unwrap()
            .starts_with(&format!("manifest line {line}:")));
        assert_eq!(fs::read_to_string(&journal).unwrap(), edited);
    }
}

#[test]
fn verify_applies_lane_and_budget_with_a_resumable_cursor() {
    let fx = Fixture::new();
    fx.bind();
    for path in ["a", "b", "c"] {
        fs::write(fx.root.join(path), b"abc").unwrap();
        let lane = if path == "b" { "elsewhere" } else { "build" };
        fx.run(&["add", "--root", "project", path, "--lane", lane])
            .unwrap();
    }
    let stopped = fx
        .run(&[
            "verify",
            "--root",
            "project",
            "--lane",
            "build",
            "--after",
            "a",
            "--budget-secs",
            "0",
        ])
        .unwrap();
    assert_eq!(stopped.exit_code, 1);
    assert_eq!(stopped.data["checked"], 0);
    assert_eq!(stopped.data["complete"], false);
    assert_eq!(stopped.data["next_after"], "a");
    assert_eq!(stopped.data["next_path"], "c");
    assert!(stopped.text.contains("--after"));
    let resumed = fx
        .run(&[
            "verify", "--root", "project", "--lane", "build", "--after", "a",
        ])
        .unwrap();
    assert_eq!(resumed.exit_code, 0);
    assert_eq!(resumed.data["checked"], 1);
    assert_eq!(resumed.data["matched"], 1);
    for value in ["241", "-1", "fast"] {
        assert_eq!(
            fx.run(&["verify", "--root", "project", "--budget-secs", value])
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
    }
}

#[test]
fn add_refuses_to_overfill_the_manifest() {
    use std::io::{BufWriter, Write};

    use oxidepm_adapter_ledger::journal::hash;

    let fx = Fixture::new();
    fx.bind();
    let dir = fx.state.join("manifests/project");
    let journal = dir.join("manifest.jsonl");
    let mut writer = BufWriter::new(fs::File::create(&journal).unwrap());
    let mut last = None;
    let empty = hash(b"");
    for sequence in 1..=20_000 {
        let path = format!("item-{sequence:05}");
        let previous = serde_json::to_string(&last).unwrap();
        let entry = format!(
            concat!(
                r#"{{"sequence":{sequence},"previous_sha256":{previous},"op":"add","path":"{path}","row":{{"#,
                r#""path":"{path}","sha256":"{empty}","size":0,"kind":"other","lane":"default","created":0,"#,
                r#""retention_class":"default","proof_class":"compiled","protected":false,"note":null}}}}"#,
            ),
            sequence = sequence,
            previous = previous,
            path = path,
            empty = empty,
        );
        let checksum = hash(entry.as_bytes());
        let line = format!("{{\"entry\":{entry},\"sha256\":\"{checksum}\"}}\n");
        writer.write_all(line.as_bytes()).unwrap();
        last = Some(hash(line.as_bytes()));
    }
    writer.flush().unwrap();
    fs::set_permissions(&journal, fs::Permissions::from_mode(0o600)).unwrap();
    let checkpoint = dir.join("manifest.head");
    fs::write(
        &checkpoint,
        json!({"records": 20_000, "sha256": last}).to_string(),
    )
    .unwrap();
    fs::set_permissions(&checkpoint, fs::Permissions::from_mode(0o600)).unwrap();
    let before = fs::metadata(&journal).unwrap().len();

    fs::write(fx.root.join("overflow"), b"abc").unwrap();
    let error = fx
        .run(&["add", "--root", "project", "overflow"])
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    assert!(error.to_string().contains("20000 rows"), "{error}");
    assert_eq!(fs::metadata(&journal).unwrap().len(), before);
}

#[test]
fn a_writer_can_finish_an_interrupted_append_but_verify_leaves_it_alone() {
    let fx = Fixture::new();
    fx.bind();
    let dir = fx.state.join("manifests/project");
    let (journal, head) = (dir.join("manifest.jsonl"), dir.join("manifest.head"));
    fs::write(fx.root.join("first"), b"one").unwrap();
    fs::write(fx.root.join("second"), b"two").unwrap();
    fx.run(&["add", "--root", "project", "first"]).unwrap();
    let checkpoint = fs::read(&head).unwrap();
    let prefix = fs::read(&journal).unwrap();
    fx.run(&["add", "--root", "project", "second"]).unwrap();
    let whole = fs::read(&journal).unwrap();
    let suffix = &whole[prefix.len()..];
    let pending = dir.join("manifest.pending");
    fs::write(&pending, suffix).unwrap();
    fs::set_permissions(&pending, fs::Permissions::from_mode(0o600)).unwrap();
    let partial = &whole[..prefix.len() + 20];
    fs::write(&journal, partial).unwrap();
    fs::write(&head, &checkpoint).unwrap();

    let refused = fx.run(&["verify", "--root", "project"]).unwrap();
    assert_eq!(refused.exit_code, 4);
    assert!(refused.data["chain_error"]
        .as_str()
        .unwrap()
        .contains("line 2"));
    assert_eq!(fs::read(&journal).unwrap(), partial);
    assert_eq!(fs::read(&head).unwrap(), checkpoint);
    assert_eq!(fs::read(&pending).unwrap(), suffix);

    let writer = fx.run(&["add", "--root", "project", "second"]).unwrap();
    assert_eq!(writer.data["changes"][0]["op"], "unchanged");
    assert_eq!(fs::read(&journal).unwrap(), whole);
    assert!(!pending.exists());
    assert_eq!(
        fx.run(&["verify", "--root", "project"]).unwrap().exit_code,
        0
    );
}

#[test]
fn the_file_size_limit_leaves_the_existing_manifest_intact() {
    use rustix::process::{getrlimit, setrlimit, Resource};

    const LIMITED_CHILD: &str = "OXIDEPM_TEST_LIMIT_MANIFEST_FILE";
    if std::env::var_os(LIMITED_CHILD).is_none() {
        let run = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "the_file_size_limit_leaves_the_existing_manifest_intact",
                "--nocapture",
            ])
            .env(LIMITED_CHILD, "1")
            .output()
            .unwrap();
        assert!(
            run.status.success(),
            "{}\n{}\n{}",
            run.status,
            String::from_utf8_lossy(&run.stdout),
            String::from_utf8_lossy(&run.stderr)
        );
        return;
    }

    let fx = Fixture::new();
    fx.bind();
    fs::write(fx.root.join("first"), b"one").unwrap();
    fs::write(fx.root.join("other"), b"two").unwrap();
    fx.run(&["add", "--root", "project", "first"]).unwrap();
    let dir = fx.state.join("manifests/project");
    let journal = dir.join("manifest.jsonl");
    let original = fs::read(&journal).unwrap();

    // SAFETY: This process runs only this test. Ignoring the signal lets a failed
    // write report its I/O error without terminating the test process.
    unsafe { libc::signal(libc::SIGXFSZ, libc::SIG_IGN) };
    let mut limit = getrlimit(Resource::Fsize);
    limit.current = Some(original.len() as u64 + 100);
    setrlimit(Resource::Fsize, limit).unwrap();

    let error = fx.run(&["add", "--root", "project", "other"]).unwrap_err();
    assert!(error.to_string().contains("file size limit"), "{error}");
    assert_eq!(fs::read(journal).unwrap(), original);
    assert!(!dir.join("manifest.pending").exists());
    assert_eq!(
        fx.run(&["verify", "--root", "project"]).unwrap().exit_code,
        0
    );
}

#[test]
fn ai_cannot_remove_protected_or_human_verified_rows_or_downgrade_proof_class() {
    let fx = Fixture::new();
    fx.bind();
    for name in ["prot", "owner", "player", "machine"] {
        fs::write(fx.root.join(name), b"v1").unwrap();
    }
    fx.run(&["add", "--root", "project", "--protected", "prot"])
        .unwrap();
    fx.run(&["add", "--root", "project", "--proof", "owner-seen", "owner"])
        .unwrap();
    fx.run(&[
        "add",
        "--root",
        "project",
        "--proof",
        "player-seen",
        "player",
    ])
    .unwrap();
    fx.run(&["add", "--root", "project", "--proof", "unit", "machine"])
        .unwrap();

    // AI actor must not remove protected, owner-seen, or player-seen rows (live or dry-run).
    for name in ["prot", "owner", "player"] {
        for dry_run in [true, false] {
            let err = fx
                .invoke(
                    &fx.root,
                    "ai",
                    dry_run,
                    &["remove", "--root", "project", name],
                )
                .unwrap_err();
            assert_eq!(
                err.kind(),
                std::io::ErrorKind::PermissionDenied,
                "remove {name} dry_run={dry_run}: {err}"
            );
        }
    }

    // AI actor must not downgrade owner-seen or player-seen rows via add --update.
    for name in ["owner", "player"] {
        fs::write(fx.root.join(name), b"v2").unwrap();
        let err = fx
            .invoke(
                &fx.root,
                "ai",
                false,
                &["add", "--root", "project", "--update", name],
            )
            .unwrap_err();
        assert_eq!(
            err.kind(),
            std::io::ErrorKind::PermissionDenied,
            "add --update {name}: {err}"
        );
    }

    // AI can still remove an unprotected machine-checked row.
    fx.invoke(
        &fx.root,
        "ai",
        false,
        &["remove", "--root", "project", "machine"],
    )
    .unwrap();

    // Human can still update and remove protected / human-verified rows.
    fx.run(&[
        "add",
        "--root",
        "project",
        "--update",
        "--proof",
        "owner-seen",
        "owner",
    ])
    .unwrap();
    fx.run(&["remove", "--root", "project", "prot"]).unwrap();
    fx.run(&["remove", "--root", "project", "owner"]).unwrap();
    fx.run(&["remove", "--root", "project", "player"]).unwrap();
}
