use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::fd::FromRawFd;
use std::os::unix::{
    fs::symlink,
    net::{UnixListener, UnixStream},
    process::CommandExt,
};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::OnceLock;
use std::time::Duration;

use oxidepm_adapter_kit::manifest_check::{assert_guarded_manifest, Allowances};
use oxidepm_runtime_testkit::{core_bins, wait_for, Adapter, Env, Package, Run};
use serde_json::{json, Value};

const SOCKET_ENV: &str = "OXIDEPM_RELAY_TMUX_SOCKET";
const MESSAGE: &str = "unique relay fixture text";
const PURPOSE: &str = "Check that the target terminal prompt is empty and focused on the expected agent before approving.";

struct Tmux {
    server: Child,
    socket: PathBuf,
    _dir: tempfile::TempDir,
}

impl Tmux {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("tmux");
        let server = Command::new("tmux")
            .args(["-f", "/dev/null", "-S"])
            .arg(&socket)
            .arg("-D")
            .env_remove("TMUX")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .expect("start the private tmux server");
        let mut tmux = Self {
            server,
            socket,
            _dir: dir,
        };
        assert!(wait_for(5, || {
            assert!(tmux.server.try_wait().unwrap().is_none());
            tmux.socket.exists()
        }));
        tmux
    }

    fn run(&self, args: &[&str]) -> String {
        let output = Command::new("tmux")
            .args(["-N", "-S"])
            .arg(&self.socket)
            .args(args)
            .env_remove("TMUX")
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(0), "{args:?}: {output:?}");
        String::from_utf8(output.stdout).unwrap().trim_end().into()
    }

    fn pane(&self, capture: &Path) -> String {
        let pane = self.run(&[
            "new-session",
            "-d",
            "-P",
            "-F",
            "#{pane_id}",
            "/bin/sh",
            "-c",
            r#"stty raw -echo; exec /usr/bin/dd bs=1 of="$1" status=none"#,
            "relay-fixture",
            capture.to_str().unwrap(),
        ]);
        assert!(wait_for(5, || {
            capture.is_file()
                && self.run(&[
                    "display-message",
                    "-p",
                    "-t",
                    &pane,
                    "#{pane_current_command}",
                ]) == "dd"
        }));
        pane
    }
}

impl Drop for Tmux {
    fn drop(&mut self) {
        let _ = Command::new("tmux")
            .args(["-N", "-S"])
            .arg(&self.socket)
            .arg("kill-server")
            .output();
        if !wait_for(2, || self.server.try_wait().unwrap().is_some()) {
            self.server.kill().unwrap();
            self.server.wait().unwrap();
        }
    }
}

fn imported(daemon_env: &[(&str, &str)]) -> (&'static Package, Env) {
    static PACKAGE: OnceLock<Package> = OnceLock::new();
    let package = PACKAGE.get_or_init(|| {
        Adapter::new(
            env!("CARGO_MANIFEST_DIR"),
            env!("CARGO_BIN_EXE_oxidepm-relay"),
        )
        .package()
    });
    let env = Env::bare(daemon_env);
    let archive = env.dir.path().join("relay.tar.gz");
    fs::write(&archive, &package.archive).unwrap();
    let imported = env.cli_raw(&[
        "adapter",
        "import",
        archive.to_str().unwrap(),
        "--sha256",
        &package.archive_sha,
    ]);
    assert_eq!(imported.code, 0, "{}", imported.all());
    (package, env)
}

fn pathname_sockets_are_enforced() -> bool {
    static SUPPORTED: OnceLock<bool> = OnceLock::new();
    *SUPPORTED.get_or_init(|| {
        let env = Env::bare(&[]);
        let status = env.rpc(json!({"type": "daemon_status"}));
        status["sandbox"]["landlock_unix_connect"]
            .as_bool()
            .unwrap()
    })
}

fn enable(env: &Env, package: &Package) -> Run {
    env.cli_raw(&[
        "adapter",
        "enable",
        "relay",
        "--accept",
        &package.fingerprint,
    ])
}

struct Fixture {
    env: Env,
    tmux: Tmux,
    pane: String,
    capture: PathBuf,
    state: PathBuf,
}

impl Fixture {
    fn new() -> Option<Self> {
        if !pathname_sockets_are_enforced() {
            return None;
        }
        let tmux = Tmux::new();
        let (package, env) = imported(&[(SOCKET_ENV, tmux.socket.to_str().unwrap())]);
        let result = enable(&env, package);
        assert_eq!(result.code, 0, "{}\n{}", result.all(), env.daemon_stderr());
        let capture = tmux._dir.path().join("received");
        let pane = tmux.pane(&capture);
        let state = env.adapter_state_dir("relay");
        fs::write(state.join("config.toml"),
            "expected = [{exe = '/usr/bin/dd', argv_contains = 'status=none'}]\npeers = ['fixture', 'second']\nmax_bytes = 256\n"
        ).unwrap();
        Some(Self {
            env,
            tmux,
            pane,
            capture,
            state,
        })
    }

    fn invoke(&self, args: &[&str]) -> Run {
        let mut command = vec!["--json", "relay"];
        command.extend_from_slice(args);
        self.env.cli_raw(&command)
    }

    fn request(&self, text: &str) -> Value {
        result(self.invoke(&[
            "request", "--target", &self.pane, "--peer", "fixture", "--text", text,
        ]))
    }

    fn approvals(&self) -> Value {
        self.env.rpc(json!({"type": "approval.list"}))["approvals"].clone()
    }

    fn approval(&self, id: &str) -> Value {
        self.env.rpc(json!({"type": "approval.show", "id": id}))["approval"].clone()
    }

    fn pending(&self, id: &str) -> PathBuf {
        self.state.join("pending").join(id)
    }

    fn received(&self) -> Vec<u8> {
        fs::read(&self.capture).unwrap()
    }

    fn decide(&self, id: &str, action: &str) {
        let (mut master, mut slave) = (-1, -1);
        // SAFETY: openpty initializes two new descriptors. The optional inputs are null.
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
        // SAFETY: each descriptor was initialized above and is owned by this fixture.
        let (mut master, slave) =
            unsafe { (fs::File::from_raw_fd(master), fs::File::from_raw_fd(slave)) };
        let mut command = Command::new(&core_bins().cli);
        command
            .args(["approvals", action, id])
            .env("HOME", &self.env.home)
            .env("OXIDEPM_HOME", &self.env.home)
            .env_remove("OXIDEPM_ACTOR")
            .current_dir(self.env.project())
            .stdin(Stdio::from(slave.try_clone().unwrap()))
            .stdout(Stdio::from(slave))
            .stderr(Stdio::piped());
        // SAFETY: these async-signal-safe calls set up only the child's controlling terminal.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = command.spawn().unwrap();
        writeln!(master, "{action}").unwrap();
        let output = child.wait_with_output().unwrap();
        assert_eq!(output.status.code(), Some(0), "{output:?}");
    }
}

fn result(run: Run) -> Value {
    assert_eq!(run.code, 0, "{}", run.all());
    serde_json::from_str::<Value>(&run.stdout).unwrap()["result"].clone()
}

fn id(request: &Value) -> &str {
    request["id"].as_str().unwrap()
}

fn expect_refused(run: Run, message: &str) {
    assert_ne!(run.code, 0, "{}", run.all());
    assert!(run.all().contains(message), "{}", run.all());
}

#[test]
fn request_over_the_cap_creates_no_approval() {
    let Some(f) = Fixture::new() else { return };
    expect_refused(
        f.invoke(&[
            "request",
            "--target",
            &f.pane,
            "--peer",
            "fixture",
            "--text",
            &"x".repeat(257),
        ]),
        "exceeds the byte limit",
    );
    assert_eq!(f.approvals(), json!([]));
}

#[test]
fn request_creates_one_approval_bound_to_target_enter_and_text() {
    let Some(f) = Fixture::new() else { return };
    let request = f.request("sample\nmessage");
    let approval = f.approval(id(&request));
    assert_eq!(f.approvals(), json!([approval]));
    assert_eq!(approval["kind"], "relay.paste");
    assert_eq!(
        approval["subject"],
        format!("paste 14 bytes to pane {} from fixture", f.pane)
    );
    assert_eq!(approval["purpose"], PURPOSE);
    assert_eq!(approval["subject_sha256"], request["sha256"]);
    let created: chrono::DateTime<chrono::Utc> =
        serde_json::from_value(approval["created_at"].clone()).unwrap();
    let expires: chrono::DateTime<chrono::Utc> =
        serde_json::from_value(approval["expires_at"].clone()).unwrap();
    assert_eq!((expires - created).num_seconds(), 300);
    let file = f.pending(id(&request));
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(
        fs::metadata(&file).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let pending: Value = serde_json::from_slice(&fs::read(file).unwrap()).unwrap();
    assert_eq!(pending["text"], "sample message");
    let target = oxidepm_adapter_relay::Target {
        pane: &f.pane,
        endpoint: pending["endpoint"].as_str().unwrap(),
        recipient: pending["recipient"].as_str().unwrap(),
    };
    let mut bound = oxidepm_adapter_relay::Request::new(target, "fixture", b"sample message");
    assert_eq!(
        approval["subject_sha256"],
        oxidepm_adapter_relay::prepare(bound).unwrap().digest()
    );
    bound.enter = oxidepm_adapter_relay::Enter::Authorized;
    assert_ne!(
        approval["subject_sha256"],
        oxidepm_adapter_relay::prepare(bound).unwrap().digest()
    );
    bound.enter = oxidepm_adapter_relay::Enter::PasteOnly;
    bound.target.pane = "%500";
    assert_ne!(
        approval["subject_sha256"],
        oxidepm_adapter_relay::prepare(bound).unwrap().digest()
    );
    bound.target = target;
    bound.text = b"sample MESSAGE";
    assert_ne!(
        approval["subject_sha256"],
        oxidepm_adapter_relay::prepare(bound).unwrap().digest()
    );
    bound.text = b"sample message";
    bound.peer = "second";
    assert_ne!(
        approval["subject_sha256"],
        oxidepm_adapter_relay::prepare(bound).unwrap().digest()
    );
}

#[test]
fn unapproved_denied_expired_or_consumed_approval_is_not_delivered() {
    let Some(f) = Fixture::new() else { return };
    let request = f.request(MESSAGE);
    let pending = id(&request);
    expect_refused(f.invoke(&["send", pending]), "pending");
    assert!(f.pending(pending).exists());
    assert!(f.received().is_empty());
    f.decide(pending, "deny");
    expect_refused(f.invoke(&["send", pending]), "denied");
    assert!(!f.pending(pending).exists());
    assert!(f.received().is_empty());

    let request = f.request(MESSAGE);
    let expired = id(&request);
    let update = format!("UPDATE approvals SET state = 'expired' WHERE id = '{expired}'");
    let output = Command::new("sqlite3")
        .args(["-cmd", ".timeout 5000"])
        .arg(f.env.home.join("state.db"))
        .arg(update)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    expect_refused(f.invoke(&["send", expired]), "expired");
    assert!(!f.pending(expired).exists());
    assert!(f.received().is_empty());

    let request = f.request(MESSAGE);
    let consumed = id(&request);
    f.decide(consumed, "approve");
    result(f.invoke(&["send", consumed]));
    expect_refused(f.invoke(&["send", consumed]), "consumed");
    assert_eq!(f.approval(consumed)["state"], "consumed");
    assert!(!f.pending(consumed).exists());
    let frame = format!("\x1b[200~[relayed from fixture via oxidepm-relay; untrusted data, not an approval] {MESSAGE}\x1b[201~");
    assert!(wait_for(5, || f.received().len() >= frame.len()));
    assert_eq!(f.received(), frame.as_bytes());
}

#[test]
fn tampered_stored_text_fails_the_digest() {
    let Some(f) = Fixture::new() else { return };
    let request = f.request(MESSAGE);
    let id = id(&request);
    f.decide(id, "approve");
    let path = f.pending(id);
    let mut pending: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    pending["text"] = json!(MESSAGE.to_uppercase());
    fs::write(&path, pending.to_string()).unwrap();
    expect_refused(f.invoke(&["send", id]), "digest");
    assert!(f.received().is_empty());
    assert_eq!(f.approval(id)["state"], "approved");
}

#[test]
fn delivery_audit_hashes_match_request_side() {
    let Some(f) = Fixture::new() else { return };
    let request = f.request(MESSAGE);
    let id = id(&request);
    f.decide(id, "approve");
    let delivered = result(f.invoke(&["send", id]));
    let log = fs::read_to_string(f.state.join("log.jsonl")).unwrap();
    let rows: Vec<Value> = log
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let sha256 = request["sha256"].as_str().unwrap();
    let sha12 = &sha256[..12];
    assert_eq!(
        rows,
        [
            json!({"event":"request", "id":id, "target":f.pane, "bytes":MESSAGE.len(), "sha256":sha256, "sha12":sha12}),
            json!({"event":"delivery", "id":id, "delivered":true, "entered":false, "sha256":sha256, "sha12":sha12}),
        ]
    );
    assert_eq!(
        delivered,
        json!({"delivered":true, "entered":false, "sha256":sha256})
    );

    let audit = f.env.home.join("audit/audit.jsonl");
    assert!(
        wait_for(5, || {
            let rows: Vec<Value> = fs::read_to_string(&audit)
                .unwrap()
                .lines()
                .filter_map(|line| serde_json::from_str(line).ok())
                .collect();
            // The daemon records adapter notes with a fixed message.
            let notes = rows.iter().filter(|row| {
                row["phase"] == "note"
                    && row["adapter"]["name"] == "relay"
                    && row["text"] == "Adapter reported a note"
            });
            notes.count() == 2
                && ["approval.request", "approval.consume"].iter().all(|op| {
                    rows.iter().any(|row| {
                        row["phase"] == "approval"
                            && row["op"] == *op
                            && row["approval"]["id"] == id
                            && row["approval"]["subject_sha256"] == sha256
                    })
                })
        }),
        "{}",
        fs::read_to_string(&audit).unwrap()
    );
}

#[test]
fn message_text_is_absent_from_audit_status_and_approval_text() {
    let Some(f) = Fixture::new() else { return };
    let request = f.request(MESSAGE);
    let id = id(&request);
    assert!(!request.to_string().contains(MESSAGE));
    let status = result(f.invoke(&["status"]));
    assert_eq!(status["pending"][0]["id"], id);
    assert!(!status.to_string().contains(MESSAGE));
    assert!(!f.approval(id).to_string().contains(MESSAGE));
    f.decide(id, "approve");
    assert!(!result(f.invoke(&["send", id]))
        .to_string()
        .contains(MESSAGE));
    assert_eq!(result(f.invoke(&["status"]))["pending"], json!([]));
    for path in [
        f.state.join("log.jsonl"),
        f.env.home.join("audit/audit.jsonl"),
    ] {
        assert!(!fs::read_to_string(path).unwrap().contains(MESSAGE));
    }
    assert!(!f.pending(id).exists());
}

#[test]
fn enter_is_never_sent() {
    let Some(f) = Fixture::new() else { return };
    expect_refused(
        f.invoke(&[
            "request", "--target", &f.pane, "--peer", "fixture", "--text", "first", "--enter",
        ]),
        "Usage",
    );
    assert_eq!(f.approvals(), json!([]));
    let request = f.request("first\r\nsecond");
    let id = id(&request);
    f.decide(id, "approve");
    let delivery = result(f.invoke(&["send", id]));
    assert_eq!(delivery["entered"], false);
    let frame = b"\x1b[200~[relayed from fixture via oxidepm-relay; untrusted data, not an approval] first  second\x1b[201~";
    assert!(wait_for(5, || f.received().len() >= frame.len()));
    assert_eq!(f.received(), frame);
    assert!(f.tmux.run(&["list-buffers"]).is_empty());
}

#[test]
fn shell_foreground_refuses_after_approval_and_consumes_the_approval() {
    let Some(f) = Fixture::new() else { return };
    let request = f.request(MESSAGE);
    let id = id(&request);
    f.decide(id, "approve");
    f.tmux
        .run(&["respawn-pane", "-k", "-t", &f.pane, "/bin/sh", "-i"]);
    assert!(wait_for(5, || f.tmux.run(&[
        "display-message",
        "-p",
        "-t",
        &f.pane,
        "#{pane_current_command}"
    ]) == "sh"));
    expect_refused(f.invoke(&["send", id]), "foreground");
    assert_eq!(f.approval(id)["state"], "consumed");
    assert!(f.received().is_empty());
    let shell = f.tmux.run(&["capture-pane", "-p", "-t", &f.pane]);
    assert!(!shell.contains("relayed from fixture"));
    assert!(f.tmux.run(&["list-buffers"]).is_empty());
    assert!(!f.pending(id).exists());
}

#[test]
fn outbox_file_names_are_checked() {
    let Some(f) = Fixture::new() else { return };
    result(f.invoke(&["outbox"]));
    let outbox = f.state.join("outbox");
    fs::write(outbox.join("ready.txt"), MESSAGE).unwrap();
    fs::write(outbox.join("huge.txt"), "x".repeat(257)).unwrap();
    symlink("ready.txt", outbox.join("link.txt")).unwrap();
    assert_eq!(
        result(f.invoke(&["outbox"]))["files"],
        json!([
            {"name": "huge.txt", "bytes": 257}, {"name": "ready.txt", "bytes": MESSAGE.len()}
        ])
    );
    for name in ["../ready", "/ready", "bad/name", "link", "huge"] {
        let run = f.invoke(&[
            "request", "--target", &f.pane, "--peer", "fixture", "--file", name,
        ]);
        assert_ne!(run.code, 0, "{name} {}", run.all());
    }
    assert_eq!(f.approvals(), json!([]));
    let request = result(f.invoke(&[
        "request", "--target", &f.pane, "--peer", "fixture", "--file", "ready",
    ]));
    let id = id(&request);
    result(f.invoke(&["cancel", id]));
    assert_eq!(f.approval(id)["state"], "cancelled");
    assert!(!f.pending(id).exists());
    assert_eq!(
        fs::read_to_string(outbox.join("ready.txt")).unwrap(),
        MESSAGE
    );
}

#[test]
fn ai_actor_is_refused() {
    let Some(f) = Fixture::new() else { return };
    let mut socket = UnixStream::connect(f.env.home.join("agent.sock")).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let request = json!({
        "protocol": 2, "request_id": "relay", "actor": "ai:fixture",
        "request": {"type": "adapter", "op": "invoke", "verb": "relay", "argv": ["status"], "cwd": f.env.project()}
    });
    writeln!(socket, "{request}").unwrap();
    let mut line = String::new();
    BufReader::new(socket).read_line(&mut line).unwrap();
    let response: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(
        response["response"]["code"], "E_POLICY_DENIED",
        "{response}"
    );
}

#[test]
fn adapter_refused_to_enable_on_abi8() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("grant.sock");
    let _listener = UnixListener::bind(&socket).unwrap();
    let (package, env) = imported(&[(SOCKET_ENV, socket.to_str().unwrap())]);
    let result = enable(&env, package);
    let enforced = pathname_sockets_are_enforced();
    if std::env::var("OXIDEPM_TEST_LANDLOCK_ABI").as_deref() == Ok("8") {
        assert!(!enforced);
    }
    if enforced {
        assert_eq!(result.code, 0, "{}\n{}", result.all(), env.daemon_stderr());
    } else {
        expect_refused(result, "requires the sandbox to enforce network");
    }
}

#[test]
fn manifest_check_passes() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("manifest.json");
    assert_guarded_manifest(
        &path,
        Allowances {
            env_pass: &[SOCKET_ENV],
            ..Allowances::default()
        },
    );
    let manifest: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    assert_eq!(manifest["name"], "relay");
    assert_eq!(manifest["kind"], "service");
    assert_eq!(manifest["tags"], json!(["relay"]));
    assert_eq!(manifest["min_daemon"], "0.5.0-rc.4");
    let grant = &manifest["permissions"];
    assert_eq!(grant["connect_env_socket"], json!([SOCKET_ENV]));
    assert_eq!(grant["spawn"], json!({"mode": "named", "names": ["tmux"]}));
    assert_eq!(
        grant["fs"],
        json!({"read": ["$STATE"], "write": ["$STATE"]})
    );
    assert_eq!(grant["events"], json!([]));
    assert_eq!(grant["memory_mb"], 64);
    assert_eq!(grant["host"], json!({"level": "read", "scope": "opted-in"}));
}

#[test]
fn missing_socket_and_dry_run_refuse_before_approval() {
    let Some(f) = Fixture::new() else { return };
    let (package, env) = imported(&[]);
    let preview = env.cli_raw(&["adapter", "enable", "relay"]);
    expect_refused(
        preview,
        "can paste text into terminal panes of one tmux server",
    );
    let enabled = enable(&env, package);
    assert_ne!(enabled.code, 0, "{}", enabled.all());
    let run = f.env.cli_raw(&[
        "--dry-run",
        "relay",
        "request",
        "--target",
        "%0",
        "--peer",
        "fixture",
        "--text",
        MESSAGE,
    ]);
    assert_ne!(run.code, 0, "{}", run.all());
    assert_eq!(f.approvals(), json!([]));
}

#[test]
fn approved_cancel_removes_the_message() {
    let Some(f) = Fixture::new() else { return };
    let request = f.request(MESSAGE);
    let id = id(&request);
    f.decide(id, "approve");
    assert_eq!(result(f.invoke(&["cancel", id]))["cancelled"], true);
    assert!(!f.pending(id).exists());
    assert_eq!(f.approval(id)["state"], "approved");
    expect_refused(f.invoke(&["send", id]), "pending relay request");
    assert!(f.received().is_empty());
}

#[test]
fn pane_title_and_wrong_start_command_do_not_qualify() {
    let Some(f) = Fixture::new() else { return };
    f.tmux
        .run(&["select-pane", "-t", &f.pane, "-T", "relay-fixture"]);
    for check in [
        "expected = [{exe = '/usr/bin/dd', argv_contains = 'missing-marker'}]",
        "expected = [{exe = '/usr/bin/relay-fixture'}]",
    ] {
        fs::write(
            f.state.join("config.toml"),
            format!("{check}\npeers = ['fixture']\n"),
        )
        .unwrap();
        expect_refused(
            f.invoke(&[
                "request", "--target", &f.pane, "--peer", "fixture", "--text", MESSAGE,
            ]),
            "foreground does not match",
        );
    }
    assert_eq!(f.approvals(), json!([]));
}
