use std::fs::{self, Permissions};
use std::io;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;

use async_trait::async_trait;
use oxidepm_adapter_proto::messages::{ActorView, InvokeParams, InvokeResult};
use oxidepm_adapter_runs::record::{State, Store};
use oxidepm_adapter_runs_kit::approval::HostCall;
use oxidepm_adapter_runs_remote::{
    invoke_with_publish, CurlOutput, PublishRunner, SshOutput, SshRunner,
};
use oxidepm_runtime_testkit::fixtures::FakeHost;
use serde_json::{json, Value};

const SPEC: &str = "device.toml";
const DEST: &str = "/device/game";
const ID: &str = "apr_0123456789abcdef0123456789abcdef";
const OTHER_ID: &str = "apr_00000000000000000000000000000000";
const PROOF: &str = "integration-tested (fake device)";
const PROFILE: &str = r#"name = "game"
profile = "batocera"
host = "fixture-device"
base = "/device"
dest = "game"
package_dir = "package"
launcher = ["launch-fixture", "name with 'quotes' and $spaces"]
display_check = ["check-fixture", "display", "two words"]
display_restart = ["restart-fixture", "restart display"]
log_seconds = 0
exclude = ["cache/"]
"#;

struct Rig {
    _root: tempfile::TempDir,
    cwd: PathBuf,
    state: PathBuf,
    host: FakeHost,
    calls: Mutex<Vec<Value>>,
    approval: Mutex<Value>,
}

impl Rig {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let cwd = root.path().join("project");
        let state = root.path().join("state");
        let host = FakeHost::new().with_real_rsync();
        fs::create_dir_all(cwd.join("package")).unwrap();
        fs::create_dir(&state).unwrap();
        fs::create_dir_all(host.root.join("device/game/cache")).unwrap();
        fs::write(cwd.join("package/created.txt"), "created").unwrap();
        fs::write(cwd.join("package/updated.txt"), "different size").unwrap();
        fs::write(cwd.join(SPEC), PROFILE).unwrap();
        fs::write(host.root.join("device/game/updated.txt"), "before").unwrap();
        fs::write(host.root.join("device/game/deleted.txt"), "remove").unwrap();
        fs::write(host.root.join("device/game/cache/keep"), "excluded").unwrap();
        fs::write(host.root.join("device/keep"), "sibling").unwrap();
        let rig = Self {
            _root: root,
            cwd,
            state,
            host,
            calls: Mutex::default(),
            approval: Mutex::default(),
        };
        rig.script(
            "realpath",
            r#"p=$3
case "$p" in
    "$FAKE_HOST_ROOT"/*) exec /usr/bin/realpath -m -- "$p" ;;
esac
if [ -f escape ]; then printf '/device-other/game\n'; exit 0; fi
if [ -f escape_before_transfer ] && [ "$(grep -c 'realpath -m --' "$FAKE_SSH_LOG")" -ge 3 ]; then
    printf '/device-other/game\n'; exit 0
fi
if [ -f escape_after_transfer ] && [ -f device/game/created.txt ]; then
    printf '/device-other/game\n'; exit 0
fi
resolved=$(/usr/bin/realpath -m -- "$FAKE_HOST_ROOT$p")
printf '%s\n' "${resolved#"$FAKE_HOST_ROOT"}"
"#,
        );
        rig.script("launch-fixture", r#"printf '%s\n' "$@" > launched"#);
        rig.script(
            "check-fixture",
            r#"printf '%s\n' "$@" > checked; [ ! -f display_dead ]"#,
        );
        rig.script("restart-fixture", r#"printf '%s\n' "$@" >> restarted"#);
        rig.script("chown", r#"printf '%s\n' "$@" > ownership"#);
        rig.script(
            "dmesg",
            r#"printf 'earlier line\n'
if [ -f launched ]; then
    [ ! -f capture_fails ] || exit 1
    printf 'new kernel line\n'
    if [ -f large_log ]; then head -c 1200000 /dev/zero | tr '\000' x; fi
fi
"#,
        );
        rig.script(
            "cat",
            r#"case "$*" in
    '/proc/4100/stat') exec /usr/bin/cat proc-stat ;;
    *) exec /usr/bin/cat "$@" ;;
esac
"#,
        );
        rig.script(
            "kill",
            r#"printf '%s\n' "$*" >> signals
case "$1" in
    -TERM) touch termed; exit 0 ;;
    -0) [ ! -f termed ] || [ -f needs_kill ] ;;
    -KILL) exit 0 ;;
    *) exit 2 ;;
esac
"#,
        );
        rig.script("sleep", "printf '%s\n' \"$*\" >> waits");
        rig
    }

    fn script(&self, name: &str, body: &str) {
        let path = self.host.bin_dir.join(name);
        fs::write(&path, format!("#!/bin/sh\nset -eu\n{body}\n")).unwrap();
        fs::set_permissions(path, Permissions::from_mode(0o700)).unwrap();
    }

    fn edit(&self, f: impl FnOnce(&str) -> String) {
        let path = self.cwd.join(SPEC);
        fs::write(&path, f(&fs::read_to_string(&path).unwrap())).unwrap();
    }

    fn file(&self, path: &str) -> PathBuf {
        self.host.root.join(path)
    }

    fn mark(&self, path: &str) {
        fs::write(self.file(path), "").unwrap();
    }

    fn read(&self, path: &str) -> String {
        fs::read_to_string(self.file(path)).unwrap()
    }

    fn invoke(&self, flags: &[&str], actor: &str, dry_run: bool) -> (InvokeResult, Vec<String>) {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let _runtime = runtime.enter();
        let mut printed = Vec::new();
        let result = invoke_with_publish(
            self,
            self,
            self,
            &self.state,
            InvokeParams {
                verb: "runs-remote".into(),
                argv: ["device", SPEC]
                    .into_iter()
                    .chain(flags.iter().copied())
                    .map(str::to_owned)
                    .collect(),
                cwd: self.cwd.to_str().unwrap().into(),
                dry_run,
                actor: ActorView {
                    class: actor.into(),
                    label: "operator".into(),
                },
                tty: false,
            },
            &mut |_, line| printed.push(line.to_owned()),
        );
        (result, printed)
    }

    fn run(&self, flags: &[&str]) -> InvokeResult {
        self.invoke(flags, "human", false).0
    }

    fn approve(&self, stop: bool) -> Value {
        let mut flags = vec!["--request"];
        if stop {
            flags.push("--stop-previous");
        }
        let result = success(self.run(&flags));
        assert_eq!(result["approval_id"], ID);
        self.approval.lock().unwrap()["state"] = json!("approved");
        result
    }

    fn untouched(&self) {
        assert!(!self.file("device/game/created.txt").exists());
        assert!(self.file("device/game/deleted.txt").exists());
        assert_eq!(self.read("device/game/updated.txt"), "before");
        assert_eq!(self.read("device/keep"), "sibling");
        assert!(!self.file("launched").exists());
        assert!(!self.file("signals").exists());
        assert!(!self.state.join("runs/records.jsonl").exists());
    }

    fn tool(&self, name: &str, args: &[String]) -> io::Result<SshOutput> {
        let mut cmd = Command::new(self.host.bin_dir.join(name));
        self.host.configure_command(&mut cmd).args(args);
        let out = cmd.output()?;
        Ok(SshOutput {
            exit_code: out.status.code(),
            stdout: String::from_utf8(out.stdout).unwrap(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        })
    }

    fn pid_record(&self, ticks: u32, group: u32) {
        fs::create_dir(self.file("device/game/.oxidepm")).unwrap();
        fs::write(
            self.file("device/game/.oxidepm/run.pid"),
            "4100 4180 123456\n",
        )
        .unwrap();
        // PID, comm, state, ppid, pgrp, then fields 6 through 21 and starttime.
        let zeroes = "0 ".repeat(16);
        fs::write(
            self.file("proc-stat"),
            format!("4100 (name ) with space) S 1 {group} {zeroes}{ticks} 0\n"),
        )
        .unwrap();
    }
}

#[async_trait]
impl SshRunner for Rig {
    async fn run(&self, argv: &[String]) -> io::Result<SshOutput> {
        let mut argv = argv.to_vec();
        let command = argv.last_mut().unwrap();
        // File reads use the fixture root. The kill and proc tools are local stand-ins.
        *command = command.replace(
            "record='/device/",
            &format!("record='{}/device/", self.host.root.display()),
        );
        self.tool("ssh", &argv)
    }
}

#[async_trait]
impl PublishRunner for Rig {
    async fn rsync(&self, argv: &[String]) -> io::Result<SshOutput> {
        self.tool("rsync", argv)
    }

    async fn curl(&self, _: &[String]) -> io::Result<CurlOutput> {
        panic!("device deploy should not run curl")
    }
}

impl HostCall for Rig {
    fn request(&self, req: Value) -> io::Result<Value> {
        self.calls.lock().unwrap().push(req.clone());
        let mut entry = self.approval.lock().unwrap();
        match req["type"].as_str().unwrap() {
            "approval.request" => {
                *entry = json!({
                    "id": ID, "requester": "adapter:runs-remote", "kind": req["kind"],
                    "subject": req["subject"], "subject_sha256": req["subject_sha256"],
                    "state": "pending",
                });
            }
            "approval.consume" => {
                if req["id"] != entry["id"]
                    || entry["state"] != "approved"
                    || ["kind", "subject", "subject_sha256"]
                        .iter()
                        .any(|key| req[key] != entry[key])
                {
                    return Ok(json!({"type": "error", "code": "E_APPROVAL_CONFLICT"}));
                }
                entry["state"] = json!("consumed");
                entry["decider"] = json!("human:operator");
            }
            _ => panic!("unexpected host call"),
        }
        Ok(json!({"type": "approval", "approval": *entry}))
    }
}

fn success(reply: InvokeResult) -> Value {
    assert_eq!(reply.exit_code, 0, "{reply:?}");
    reply.result.unwrap()
}

fn refused(reply: InvokeResult, message: &str) {
    assert_ne!(reply.exit_code, 0, "{reply:?}");
    assert!(
        reply.result.unwrap().to_string().contains(message),
        "expected {message}"
    );
}

#[test]
fn default_and_dry_run_only_inspect_the_device() {
    let rig = Rig::new();
    let (plan, shown) = rig.invoke(&[], "human", false);
    let plan = success(plan);
    assert_eq!(plan, success(rig.invoke(&[], "human", true).0));
    assert_eq!(plan["proof_level"], PROOF);
    assert_eq!(plan["dest"], DEST);
    assert!(shown.iter().any(|line| line.contains("deleted.txt")));
    assert_eq!(rig.host.ssh_calls().len(), 2);
    assert!(rig
        .host
        .ssh_calls()
        .iter()
        .all(|line| line.contains("realpath -m --")));
    assert!(rig
        .host
        .rsync_calls()
        .iter()
        .all(|line| line.contains("\t--dry-run\t")));
    assert!(rig.calls.lock().unwrap().is_empty());
    rig.untouched();
}

#[test]
fn preview_counts_match_real_rsync_itemization() {
    let rig = Rig::new();
    let plan = success(rig.run(&[]));
    let argv: Vec<_> = rig.host.rsync_calls()[0]
        .split('\t')
        .skip(1)
        .map(str::to_owned)
        .collect();
    let rsync = rig.tool("rsync", &argv).unwrap();
    assert_eq!(rsync.exit_code, Some(0), "{}", rsync.stderr);
    let mut files: Vec<_> = rsync
        .stdout
        .lines()
        .filter(|line| line.starts_with(">f") || line.starts_with("*deleting"))
        .collect();
    files.sort_unstable();
    assert_eq!(files.len(), 3, "{}", rsync.stdout);
    assert!(files[0].starts_with("*deleting") && files[0].ends_with("deleted.txt"));
    assert_eq!(files[1], ">f+++++++++ created.txt");
    assert!(files[2].starts_with(">f") && files[2].ends_with("updated.txt"));
    assert_eq!(plan["created"], 1);
    assert_eq!(plan["updated"], 1);
    assert_eq!(plan["deleted"], 1);
    assert_eq!(plan["deleted_names"], json!(["deleted.txt"]));
    rig.untouched();
}

#[test]
fn requests_once_and_refuses_wrong_pending_and_consumed_approvals() {
    let rig = Rig::new();
    let requested = success(rig.run(&["--request"]));
    assert_eq!(requested["approval_id"], ID);
    assert_eq!(rig.calls.lock().unwrap().len(), 1);
    assert_eq!(rig.calls.lock().unwrap()[0]["kind"], "runs.device");
    refused(rig.run(&["--approval", ID]), "E_APPROVAL_CONFLICT");
    rig.approval.lock().unwrap()["state"] = json!("approved");
    refused(rig.run(&["--approval", OTHER_ID]), "E_APPROVAL_CONFLICT");
    rig.untouched();
    success(rig.run(&["--approval", ID]));
    refused(rig.run(&["--approval", ID]), "E_APPROVAL_CONFLICT");
    assert_eq!(
        rig.host
            .rsync_calls()
            .iter()
            .filter(|line| !line.contains("--dry-run"))
            .count(),
        1
    );
}

#[test]
fn a_package_edit_invalidates_an_approval_even_with_the_same_itemized_list() {
    let rig = Rig::new();
    let approved = rig.approve(false);
    fs::write(rig.cwd.join("package/created.txt"), "changed").unwrap();
    let changed = success(rig.run(&[]));
    assert_eq!(changed["itemized_sha256"], approved["itemized_sha256"]);
    assert_ne!(changed["plan_digest"], approved["plan_digest"]);
    refused(rig.run(&["--approval", ID]), "E_APPROVAL_CONFLICT");
    rig.untouched();
}

#[test]
fn deletion_list_and_stop_flag_are_bound_to_the_approval() {
    let rig = Rig::new();
    rig.approve(false);
    refused(
        rig.run(&["--approval", ID, "--stop-previous"]),
        "E_APPROVAL_CONFLICT",
    );
    rig.mark("device/game/extra.txt");
    refused(rig.run(&["--approval", ID]), "E_APPROVAL_CONFLICT");
    rig.untouched();
}

#[test]
fn approved_transfer_stays_in_dest_and_records_launch_and_log() {
    let rig = Rig::new();
    rig.edit(|text| format!("{text}owner = \"player:games\"\n"));
    rig.mark("large_log");
    rig.approve(false);
    let (reply, printed) = rig.invoke(&["--approval", ID], "human", false);
    let result = success(reply);
    assert_eq!(result["proof_level"], PROOF);
    assert!(!result.to_string().contains("owner-seen"));
    assert!(!printed.join("\n").contains("new kernel line"));
    assert_eq!(result["deleted"], 1);
    assert_eq!(result["display"], "healthy");
    assert_eq!(result["previous"], "not requested");
    assert_eq!(rig.read("device/game/created.txt"), "created");
    assert_eq!(rig.read("device/game/updated.txt"), "different size");
    assert!(!rig.file("device/game/deleted.txt").exists());
    assert_eq!(rig.read("device/game/cache/keep"), "excluded");
    assert_eq!(rig.read("device/keep"), "sibling");
    assert_eq!(
        rig.read("launched"),
        format!("name with 'quotes' and $spaces\n{DEST}\n")
    );
    assert_eq!(rig.read("checked"), "display\ntwo words\n");
    assert_eq!(
        rig.read("ownership"),
        "-R\n--\nplayer:games\n/device/game\n"
    );
    assert!(!rig.file("restarted").exists());
    let transfer = rig.host.rsync_calls().pop().unwrap();
    assert!(!transfer.contains("--dry-run"));
    assert!(transfer.contains("\t--delete\t"));
    assert_eq!(
        transfer.split('\t').next_back(),
        Some("fixture-device:/device/game/")
    );
    let calls = rig.host.ssh_calls();
    let launch = calls
        .iter()
        .find(|line| line.contains("launch-fixture"))
        .unwrap();
    assert!(launch.contains("'launch-fixture' 'name with "));
    assert!(launch.contains("' '/device/game'"));
    let log = Path::new(result["kernel_log"].as_str().unwrap());
    assert!(log.starts_with(rig.state.join("device")));
    assert_eq!(log.file_name().unwrap(), "kernel.log");
    assert_eq!(
        fs::metadata(log).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let text = fs::read_to_string(log).unwrap();
    assert!(text.starts_with("new kernel line\n"));
    assert!(!text.contains("earlier line"));
    assert_eq!(text.len(), 1024 * 1024);
    let records = Store::open(&rig.state).unwrap().records().unwrap();
    assert_eq!(records.last().unwrap().state, State::Passed);
    assert!(records.iter().any(|r| r.detail["step"] == "rsync"));
    assert!(records.iter().any(|r| r.detail["step"] == "kernel_log"));
}

#[test]
fn path_resolution_refuses_escape_before_an_approval() {
    let rig = Rig::new();
    rig.mark("escape");
    refused(rig.run(&["--request"]), "destination resolves outside");
    assert!(rig.calls.lock().unwrap().is_empty());
    assert_eq!(rig.host.rsync_calls().len(), 1);
    rig.untouched();
}

#[test]
fn path_resolution_is_checked_again_after_the_transfer() {
    let rig = Rig::new();
    rig.edit(|text| format!("{text}owner = \"player\"\n"));
    rig.mark("escape_after_transfer");
    rig.approve(false);
    refused(rig.run(&["--approval", ID]), "destination resolves outside");
    assert!(rig.file("device/game/created.txt").exists());
    assert!(!rig.file("ownership").exists());
    assert!(!rig.file("launched").exists());
}

#[test]
fn path_resolution_is_checked_again_before_the_transfer() {
    let rig = Rig::new();
    rig.approve(false);
    rig.mark("escape_before_transfer");
    refused(rig.run(&["--approval", ID]), "destination resolves outside");
    assert!(rig
        .host
        .rsync_calls()
        .iter()
        .all(|line| line.contains("--dry-run")));
    assert!(!rig.file("device/game/created.txt").exists());
    assert!(!rig.file("launched").exists());
}

#[test]
fn stop_uses_the_record_in_the_resolved_destination() {
    let rig = Rig::new();
    rig.pid_record(123456, 4180);
    fs::rename(rig.file("device/game"), rig.file("device/alternate")).unwrap();
    symlink("alternate", rig.file("device/game")).unwrap();
    rig.approve(true);
    let result = success(rig.run(&["--approval", ID, "--stop-previous"]));
    assert_eq!(result["resolved_dest"], "/device/alternate");
    assert_eq!(result["previous"], "stopped");
    assert!(rig.read("signals").starts_with("-TERM -- -4180\n"));
    assert!(rig.file("device/alternate/created.txt").exists());
}

#[test]
fn valid_pid_records_signal_only_the_validated_group() {
    for needs_kill in [false, true] {
        let rig = Rig::new();
        rig.pid_record(123456, 4180);
        if needs_kill {
            rig.mark("needs_kill");
        }
        rig.approve(true);
        let result = success(rig.run(&["--approval", ID, "--stop-previous"]));
        assert_eq!(result["previous"], "stopped");
        let calls = rig.read("signals");
        assert!(calls.lines().all(|line| line.ends_with(" -- -4180")));
        assert_eq!(
            calls
                .lines()
                .filter(|line| line.starts_with("-TERM"))
                .count(),
            1
        );
        assert_eq!(
            calls
                .lines()
                .filter(|line| line.starts_with("-KILL"))
                .count(),
            usize::from(needs_kill)
        );
        assert_eq!(
            rig.read("waits")
                .lines()
                .filter(|line| *line == "1")
                .count(),
            if needs_kill { 5 } else { 0 }
        );
    }
}

#[test]
fn missing_or_mismatched_pid_records_signal_nothing() {
    for record in [None, Some((123457, 4180)), Some((123456, 4181))] {
        let rig = Rig::new();
        if let Some((ticks, group)) = record {
            rig.pid_record(ticks, group);
        }
        rig.approve(true);
        let result = success(rig.run(&["--stop-previous", "--approval", ID]));
        assert_eq!(result["previous"], "not stopped (no valid pid record)");
        assert!(!rig.file("signals").exists());
    }
}

#[test]
fn display_restart_runs_once_only_after_a_failed_check() {
    let rig = Rig::new();
    rig.mark("display_dead");
    rig.approve(false);
    let result = success(rig.run(&["--approval", ID]));
    assert_eq!(result["display"], "restarted");
    assert_eq!(rig.read("restarted"), "restart display\n");
}

#[test]
fn failed_capture_display_or_launcher_cannot_pass() {
    let rig = Rig::new();
    rig.mark("capture_fails");
    rig.approve(false);
    refused(rig.run(&["--approval", ID]), "capture");

    let rig = Rig::new();
    rig.mark("display_dead");
    rig.script("restart-fixture", "exit 1");
    rig.approve(false);
    refused(rig.run(&["--approval", ID]), "display restart");

    let rig = Rig::new();
    rig.script("launch-fixture", "exit 1");
    rig.approve(false);
    refused(rig.run(&["--approval", ID]), "launcher");
}

#[test]
fn invalid_profiles_and_symlinked_packages_are_refused_before_remote_calls() {
    for (old, new) in [
        ("cache/", "../cache"),
        ("cache/", "/cache"),
        ("batocera", "other"),
        ("dest = \"game\"", "dest = \"/top\""),
        ("game\"", "game\\n\""),
        ("launcher = [", "launcher = [\"nul\\u0000\", "),
    ] {
        let rig = Rig::new();
        rig.edit(|text| text.replace(old, new));
        assert_ne!(rig.run(&[]).exit_code, 0);
        assert!(rig.host.rsync_calls().is_empty());
        assert!(rig.host.ssh_calls().is_empty());
    }
    let rig = Rig::new();
    symlink("created.txt", rig.cwd.join("package/link")).unwrap();
    refused(rig.run(&[]), "symbolic links");
    assert!(rig.host.rsync_calls().is_empty());
}

#[test]
fn ai_actor_and_dry_run_approval_are_refused_before_remote_calls() {
    let rig = Rig::new();
    assert_eq!(rig.invoke(&["--request"], "ai", false).0.exit_code, 1);
    refused(
        rig.invoke(&["--request"], "human", true).0,
        "live invocation",
    );
    assert!(rig.calls.lock().unwrap().is_empty());
    assert!(rig.host.rsync_calls().is_empty());
    assert!(rig.host.ssh_calls().is_empty());
}
