//! Archive retention through the relayed command with temporary packages.

use std::fs::{self, File};
use std::io::{BufRead, BufReader, Write};
use std::os::fd::FromRawFd;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use oxidepm_runtime_testkit::{core_bins, Adapter, Env, Package, Run};
use serde_json::{json, Value};

const OLD: &str = "20260101-000000-first";
const NEXT: &str = "20260101-000001-second-sm5low";
const NEW: &str = "20260101-000002-third";
const EXTRA: &str = "20260101-000003-fourth";
const MISSING: &str = "ret-1700000000000-abcdef";
const UNKNOWN_APPROVAL: &str = "apr_00000000000000000000000000000000";
const OLD_ID: &str = "pkg-1-000001";

struct Fixture {
    env: Env,
    archive: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        Self::with_env(Env::new(adapter()))
    }

    fn with_env(env: Env) -> Self {
        let archive = env.project().join(".oxidepm/unreal/archives");
        fs::create_dir_all(&archive).unwrap();
        let fixture = Self { env, archive };
        fixture.package(OLD, 1);
        fixture.package(NEXT, 2);
        fixture.package(NEW, 3);
        fixture
    }

    fn package(&self, name: &str, created: u32) -> u64 {
        let path = self.archive.join(name);
        fs::create_dir_all(path.join("Linux")).unwrap();
        let manifest = json!({
            "schema": "unreal-package",
            "version": 1,
            "id": format!("pkg-{created}-{created:06x}"),
            "created_ms": created,
            "variant": if name.ends_with("-sm5low") { "sm5-low" } else { "normal" },
        })
        .to_string();
        fs::write(path.join("package-manifest.json"), &manifest).unwrap();
        fs::write(path.join("Linux/Game.pak"), b"game data").unwrap();
        manifest.len() as u64 + 9
    }

    fn root(&self) -> &str {
        self.archive.to_str().unwrap()
    }

    fn run(&self, options: &[&str], args: &[&str]) -> Run {
        self.env.cli_raw(
            &[
                &["--json"][..],
                options,
                &["unreal-package", "retain"],
                args,
            ]
            .concat(),
        )
    }

    fn plan(&self) -> Value {
        reply(
            self.run(
                &[],
                &["plan", "--archive-root", self.root(), "--keep-last", "1"],
            ),
            0,
        )["plan"]
            .clone()
    }

    fn plan_path(&self, id: &str) -> PathBuf {
        self.state().join(format!("plan-{id}.json"))
    }

    fn state(&self) -> PathBuf {
        self.env
            .adapter_state_dir("unreal")
            .join("unreal/retention")
    }

    fn request(&self, plan: &Value) -> Value {
        reply(self.run(&[], &["request", id(plan)]), 0)["approval"].clone()
    }

    fn apply(&self, plan: &Value, approval: &str) -> Run {
        self.run(&[], &["apply", id(plan), "--approval", approval])
    }

    fn protected(&self, plan: &Value, approval: &str, code: i32, message: &str) {
        let before = listing(&self.archive);
        let result = self.apply(plan, approval);
        assert_eq!(result.code, code, "{}", result.all());
        assert!(result.all().contains(message), "{}", result.all());
        assert_eq!(listing(&self.archive), before);
    }

    fn approval_state(&self, id: &str) -> Value {
        self.env.rpc(json!({"type": "approval.show", "id": id}))["approval"]["state"].clone()
    }
}

fn adapter() -> &'static Adapter {
    static ADAPTER: OnceLock<Adapter> = OnceLock::new();
    ADAPTER.get_or_init(|| {
        Adapter::new(
            env!("CARGO_MANIFEST_DIR"),
            env!("CARGO_BIN_EXE_oxidepm-unreal"),
        )
    })
}

fn reply(run: Run, code: i32) -> Value {
    assert_eq!(run.code, code, "{}", run.all());
    serde_json::from_str::<Value>(&run.stdout).unwrap()["result"].clone()
}

fn id(value: &Value) -> &str {
    value["id"].as_str().unwrap()
}

fn names(value: &Value) -> Vec<&str> {
    value
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["name"].as_str().unwrap())
        .collect()
}

fn listing(root: &Path) -> Vec<(PathBuf, u64)> {
    fn visit(root: &Path, relative: &Path, entries: &mut Vec<(PathBuf, u64)>) {
        for entry in fs::read_dir(root.join(relative)).unwrap() {
            let entry = entry.unwrap();
            let path = relative.join(entry.file_name());
            let meta = fs::symlink_metadata(entry.path()).unwrap();
            entries.push((path.clone(), if meta.is_file() { meta.len() } else { 0 }));
            if meta.is_dir() {
                visit(root, &path, entries);
            }
        }
    }
    let mut entries = Vec::new();
    visit(root, Path::new(""), &mut entries);
    entries.sort();
    entries
}

fn approve(env: &Env, id: &str) {
    let (mut master, mut slave) = (-1, -1);
    // SAFETY: openpty initializes both descriptors and the optional arguments are null.
    assert_eq!(
        unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null(),
            )
        },
        0
    );
    // SAFETY: the two descriptors returned by openpty are owned by this test.
    let (mut master, slave) = unsafe { (File::from_raw_fd(master), File::from_raw_fd(slave)) };
    let mut command = Command::new(&core_bins().cli);
    command
        .args(["approvals", "approve", id])
        .env("HOME", &env.home)
        .env("OXIDEPM_HOME", &env.home)
        .env_remove("OXIDEPM_ACTOR")
        .current_dir(env.project())
        .stdin(Stdio::from(slave.try_clone().unwrap()))
        .stdout(Stdio::from(slave))
        .stderr(Stdio::piped());
    // SAFETY: this gives the child a controlling terminal on its configured stdin before exec.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = command.spawn().unwrap();
    master.write_all(b"approve\n").unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn plan_and_list_show_sizes_and_preserve_the_archive_tree() {
    let fixture = Fixture::new();
    let mut expected = fixture.package(OLD, 1);
    fs::write(fixture.archive.join(OLD).join("empty"), b"").unwrap();
    symlink("../empty", fixture.archive.join(OLD).join("Linux/link")).unwrap();
    fs::write(fixture.archive.join(OLD).join("Linux/other"), b"bytes").unwrap();
    expected += 5;
    let list = reply(
        fixture.run(&[], &["list", "--archive-root", fixture.root()]),
        0,
    );
    assert_eq!(names(&list["kept"]), [OLD, NEXT, NEW]);
    assert!(names(&list["candidates"]).is_empty());
    assert!(!fixture.state().exists());
    let preview = reply(
        fixture.run(
            &["--dry-run"],
            &["plan", "--archive-root", fixture.root(), "--keep-last", "1"],
        ),
        0,
    );
    assert_eq!(names(&preview["candidates"]), [OLD, NEXT]);
    assert!(!fixture.state().exists());
    let before = listing(&fixture.archive);
    let plan = fixture.plan();
    assert!(id(&plan).starts_with("ret-"));
    assert_eq!(plan["archive_root"], fixture.root());
    assert_eq!(names(&plan["candidates"]), [OLD, NEXT]);
    assert_eq!(plan["candidates"][0]["bytes"], expected);
    assert_eq!(plan["candidates"][0]["files"], 5);
    assert!(plan["candidates"][0]["reason"].is_string());
    let saved = fixture.plan_path(id(&plan));
    assert_eq!(
        fs::metadata(&saved).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&fs::read(saved).unwrap()).unwrap(),
        plan
    );
    let text = fixture.env.cli_raw(&[
        "unreal-package",
        "retain",
        "plan",
        "--archive-root",
        fixture.root(),
        "--keep-last",
        "1",
    ]);
    assert_eq!(text.code, 0, "{}", text.all());
    assert!(
        text.stdout.contains(&format!("{expected} bytes")),
        "{}",
        text.all()
    );
    assert!(text.stdout.contains("total"), "{}", text.all());
    assert_eq!(listing(&fixture.archive), before);
}

#[test]
fn newest_order_uses_manifest_time_with_name_as_tie_break() {
    let fixture = Fixture::new();
    fixture.package(OLD, 9);
    fixture.package(NEXT, 9);
    let plan = fixture.plan();
    assert_eq!(names(&plan["kept"]), [NEXT]);
    assert_eq!(names(&plan["candidates"]), [NEW, OLD]);
}

#[test]
fn refuses_missing_unreadable_and_expired_plans() {
    let fixture = Fixture::new();
    fixture.protected(
        &json!({"id": MISSING}),
        UNKNOWN_APPROVAL,
        3,
        "plan is stale, make a new one",
    );
    let plan = fixture.plan();
    let path = fixture.plan_path(id(&plan));
    fs::write(&path, b"{").unwrap();
    fixture.protected(&plan, UNKNOWN_APPROVAL, 3, "plan is stale, make a new one");
    let mut expired = fixture.plan();
    expired["created_ms"] = json!(1);
    fs::write(fixture.plan_path(id(&expired)), expired.to_string()).unwrap();
    fixture.protected(
        &expired,
        UNKNOWN_APPROVAL,
        3,
        "plan is stale, make a new one",
    );
    assert_eq!(fixture.run(&[], &["request", id(&expired)]).code, 3);
}

#[test]
fn refuses_changes_in_archives_and_protections() {
    let fixture = Fixture::new();
    let plan = fixture.plan();
    fixture.package(EXTRA, 4);
    fixture.protected(&plan, UNKNOWN_APPROVAL, 3, "plan is stale, make a new one");

    let plan = fixture.plan();
    fs::write(
        fixture.archive.join("KEEP"),
        format!("# Keep for later\n{OLD}\n"),
    )
    .unwrap();
    fixture.protected(&plan, UNKNOWN_APPROVAL, 3, "plan is stale, make a new one");

    let plan = fixture.plan();
    fs::write(fixture.archive.join(NEXT).join("NEEDED"), b"").unwrap();
    fixture.protected(&plan, UNKNOWN_APPROVAL, 3, "plan is stale, make a new one");

    let plan = fixture.plan();
    fs::write(
        fixture.archive.join(EXTRA).join("Linux/Game.pak"),
        b"more data",
    )
    .unwrap();
    // Alter a candidate's nested payload without changing the archive root listing.
    fs::write(
        fixture.archive.join(NEW).join("Linux/Game.pak"),
        b"new payload",
    )
    .unwrap();
    fixture.protected(&plan, UNKNOWN_APPROVAL, 3, "plan is stale, make a new one");
}

#[test]
fn changing_a_foreign_entry_invalidates_the_root_listing() {
    let fixture = Fixture::new();
    let note = fixture.archive.join("notes.txt");
    fs::write(&note, b"notes").unwrap();
    let plan = fixture.plan();
    fs::write(&note, b"updated notes").unwrap();
    fixture.protected(&plan, UNKNOWN_APPROVAL, 3, "plan is stale, make a new one");
}

#[test]
fn keeps_foreign_entries_and_refuses_a_swapped_archive() {
    let fixture = Fixture::new();
    let outside = fixture.env.dir.path().join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("keep"), b"outside").unwrap();
    fs::create_dir(fixture.archive.join("20260104-123456-foreign")).unwrap();
    fs::write(fixture.archive.join("20260105-123456-file"), b"unrelated").unwrap();
    symlink(&outside, fixture.archive.join("20260106-123456-link")).unwrap();
    fixture.package("wrong-name", 10);
    let invalid = "20260107-123456-invalid";
    fixture.package(invalid, 11);
    fs::write(
        fixture.archive.join(invalid).join("package-manifest.json"),
        b"{}",
    )
    .unwrap();
    let plan = fixture.plan();
    assert_eq!(
        names(&plan["foreign"]),
        [
            "20260104-123456-foreign",
            "20260105-123456-file",
            "20260106-123456-link",
            "20260107-123456-invalid",
            "wrong-name",
        ]
    );
    assert_eq!(names(&plan["candidates"]), [OLD, NEXT]);
    fs::rename(
        fixture.archive.join(OLD),
        fixture.env.project().join("moved"),
    )
    .unwrap();
    symlink(&outside, fixture.archive.join(OLD)).unwrap();
    fixture.protected(&plan, UNKNOWN_APPROVAL, 3, "plan is stale, make a new one");
    assert_eq!(fs::read(outside.join("keep")).unwrap(), b"outside");
}

#[test]
fn refuses_unconfined_roots_and_out_of_range_keep_counts() {
    let fixture = Fixture::new();
    let link = fixture.env.project().join("link");
    symlink(&fixture.archive, &link).unwrap();
    for path in [fixture.env.dir.path(), link.as_path(), Path::new("/")] {
        let run = fixture.run(&[], &["plan", "--archive-root", path.to_str().unwrap()]);
        assert_eq!(run.code, 2, "{}", run.all());
        assert!(run.all().contains("archive root"), "{}", run.all());
    }
    for value in ["0", "101"] {
        let run = fixture.run(
            &[],
            &[
                "plan",
                "--archive-root",
                fixture.root(),
                "--keep-last",
                value,
            ],
        );
        assert_eq!(run.code, 2, "{}", run.all());
        assert!(run.all().contains("1 to 100"), "{}", run.all());
    }
}

#[test]
fn markers_accept_package_ids_and_names_and_refuse_foreign_folders() {
    let fixture = Fixture::new();
    let marker = fixture.archive.join(OLD).join("NEEDED");
    reply(fixture.run(&[], &["need", OLD_ID]), 0);
    assert_eq!(fs::read(&marker).unwrap(), b"");
    assert_ne!(fixture.run(&[], &["need", OLD]).code, 0);
    assert_eq!(fixture.plan()["needed"], json!([OLD]));
    reply(fixture.run(&[], &["unneed", OLD]), 0);
    assert!(!marker.exists());
    assert!(fixture.plan()["needed"].as_array().unwrap().is_empty());
    fs::create_dir(fixture.archive.join(EXTRA)).unwrap();
    assert_ne!(fixture.run(&[], &["need", EXTRA]).code, 0);
    assert!(!fixture.archive.join(EXTRA).join("NEEDED").exists());
    let preview = fixture.run(&["--dry-run"], &["need", OLD]);
    assert_ne!(preview.code, 0, "{}", preview.all());
    assert!(!marker.exists());
}

#[test]
fn applies_only_approved_candidates_and_records_the_result() {
    let fixture = Fixture::new();
    fixture.package(EXTRA, 4);
    fixture.package("20260101-000004-fifth", 5);
    fs::write(
        fixture.archive.join("KEEP"),
        format!("  {OLD} # keep this build\n"),
    )
    .unwrap();
    fs::write(fixture.archive.join(NEXT).join("NEEDED"), b"").unwrap();
    let outside = fixture.env.dir.path().join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("keep"), b"outside").unwrap();
    symlink(&outside, fixture.archive.join("20260102-000005-link")).unwrap();
    symlink(&outside, fixture.archive.join(NEW).join("Linux/outside")).unwrap();
    let plan = fixture.plan();
    assert_eq!(names(&plan["candidates"]), [NEW, EXTRA]);
    assert_eq!(plan["keep_names"], json!([OLD]));
    assert_eq!(plan["needed"], json!([NEXT]));

    fixture.protected(&plan, UNKNOWN_APPROVAL, 1, "E_APPROVAL_NOT_FOUND");
    let approval = fixture.request(&plan);
    assert_eq!(approval["kind"], "unreal.retention");
    assert_eq!(approval["requester"], "adapter:unreal");
    let approval_id = id(&approval);
    fixture.protected(&plan, approval_id, 1, "expected approved");
    approve(&fixture.env, approval_id);
    let before = listing(&fixture.archive);
    let dry = fixture.run(
        &["--dry-run"],
        &["apply", id(&plan), "--approval", approval_id],
    );
    assert_ne!(dry.code, 0, "{}", dry.all());
    assert_eq!(listing(&fixture.archive), before);
    assert_eq!(fixture.approval_state(approval_id), "approved");

    let result = reply(fixture.apply(&plan, approval_id), 0);
    assert_eq!(names(&result["deleted"]), [NEW, EXTRA]);
    assert_eq!(result["deleted"][0]["files"], 3);
    assert_eq!(
        result["deleted"][0]["bytes"],
        plan["candidates"][0]["bytes"]
    );
    assert_eq!(result["skipped"], json!([]));
    assert!(!fixture.plan_path(id(&plan)).exists());
    assert!(fixture.archive.join(OLD).is_dir());
    assert!(fixture.archive.join(NEXT).is_dir());
    assert!(fixture.archive.join("20260101-000004-fifth").is_dir());
    assert_eq!(fs::read(outside.join("keep")).unwrap(), b"outside");
    assert_eq!(fixture.approval_state(approval_id), "consumed");
    let log = fs::read_to_string(fixture.state().join("log.jsonl")).unwrap();
    assert_eq!(log.lines().count(), 1);
    let record: Value = serde_json::from_str(log.trim_end()).unwrap();
    assert_eq!(record["plan_id"], id(&plan));
    assert_eq!(record["approval_id"], approval_id);
    assert_eq!(record["deleted"], result["deleted"]);
    assert_eq!(record["skipped"], result["skipped"]);

    let next = fixture.plan();
    fixture.protected(&next, approval_id, 1, "E_APPROVAL");
}

#[test]
fn a_busy_archive_keeps_the_plan_and_its_consumed_approval_cannot_be_reused() {
    let fixture = Fixture::new();
    let plan = fixture.plan();
    let approval = fixture.request(&plan);
    let approval_id = id(&approval);
    approve(&fixture.env, approval_id);

    let guard = File::open(fixture.archive.join(OLD)).unwrap();
    rustix::fs::flock(&guard, rustix::fs::FlockOperation::NonBlockingLockExclusive).unwrap();
    let before = listing(&fixture.archive);
    let result = reply(fixture.apply(&plan, approval_id), 1);
    assert_eq!(result["deleted"], json!([]));
    assert_eq!(names(&result["skipped"]), [OLD, NEXT]);
    assert!(fixture.plan_path(id(&plan)).is_file());
    assert_eq!(fixture.approval_state(approval_id), "consumed");
    assert_eq!(listing(&fixture.archive), before);

    drop(guard);
    fixture.protected(&plan, approval_id, 1, "approval is consumed");
    let next_approval = fixture.request(&plan);
    approve(&fixture.env, id(&next_approval));
    let result = reply(fixture.apply(&plan, id(&next_approval)), 0);
    assert_eq!(names(&result["deleted"]), [OLD, NEXT]);
    let log = fs::read_to_string(fixture.state().join("log.jsonl")).unwrap();
    let lines: Vec<Value> = log
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[0]["skipped"][0]["name"], OLD);
    assert_eq!(lines[1]["deleted"][0]["name"], OLD);
}

#[test]
fn an_approval_binds_even_plan_fields_that_leave_the_candidates_unchanged() {
    let fixture = Fixture::new();
    let mut plan = fixture.plan();
    let approval = fixture.request(&plan);
    approve(&fixture.env, id(&approval));
    plan["created_ms"] = json!(plan["created_ms"].as_i64().unwrap() - 1);
    fs::write(fixture.plan_path(id(&plan)), plan.to_string()).unwrap();
    fixture.protected(&plan, id(&approval), 1, "action does not match");
    assert_eq!(fixture.approval_state(id(&approval)), "approved");
}

#[test]
fn the_agent_socket_cannot_apply_retention() {
    let fixture = Fixture::new();
    let plan = fixture.plan();
    let before = listing(&fixture.archive);
    let mut socket = UnixStream::connect(fixture.env.home.join("agent.sock")).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let envelope = json!({
        "protocol": 2,
        "request_id": "retention",
        "actor": "ai:builder",
        "request": {
            "type": "adapter", "op": "invoke", "verb": "unreal-package",
            "cwd": fixture.env.project(),
            "argv": ["retain", "apply", id(&plan), "--approval", UNKNOWN_APPROVAL],
        },
    });
    writeln!(socket, "{envelope}").unwrap();
    let mut line = String::new();
    BufReader::new(socket).read_line(&mut line).unwrap();
    let response: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(
        response["response"]["code"], "E_POLICY_DENIED",
        "{response}"
    );
    assert_eq!(listing(&fixture.archive), before);
}

#[test]
fn terminal_approval_flows_through_the_enforced_daemon() {
    static PACKAGE: OnceLock<Package> = OnceLock::new();
    let env = Env::bare(&[]);
    let package = PACKAGE.get_or_init(|| adapter().package());
    let archive = env.dir.path().join("unreal.tar.gz");
    fs::write(&archive, &package.archive).unwrap();
    let run = env.cli_raw(&[
        "adapter",
        "import",
        archive.to_str().unwrap(),
        "--sha256",
        &package.archive_sha,
    ]);
    assert_eq!(run.code, 0, "{}", run.all());
    let run = env.cli_raw(&[
        "adapter",
        "enable",
        "unreal",
        "--accept",
        &package.fingerprint,
    ]);
    let diagnostics = run.all();
    if run.code != 0
        && (diagnostics.contains("requires the sandbox to enforce")
            || diagnostics.contains("this system cannot enforce"))
    {
        writeln!(
            std::io::stderr().lock(),
            "Skipping enforced approval fixture: {}",
            diagnostics.trim()
        )
        .unwrap();
        return;
    }
    assert_eq!(run.code, 0, "{}\n{}", run.all(), env.daemon_stderr());
    let fixture = Fixture::with_env(env);
    let plan = fixture.plan();
    let approval = fixture.request(&plan);
    approve(&fixture.env, id(&approval));
    assert_eq!(
        names(&reply(fixture.apply(&plan, id(&approval)), 0)["deleted"]),
        [OLD, NEXT]
    );
}

#[test]
fn plans_an_archive_with_fifty_thousand_files() {
    let fixture = Fixture::new();
    let folder = fixture.archive.join(OLD).join("Linux");
    for index in 0..50_000 {
        File::create(folder.join(format!("file-{index:05}"))).unwrap();
    }
    let start = Instant::now();
    let plan = fixture.plan();
    let elapsed = start.elapsed();
    writeln!(
        std::io::stderr().lock(),
        "Retention planned a 50,000-file archive in {elapsed:.3?}"
    )
    .unwrap();
    assert_eq!(plan["candidates"][0]["files"], 50_002);
    assert!(elapsed < Duration::from_secs(3600));
}
