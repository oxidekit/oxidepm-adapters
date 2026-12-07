use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::fd::FromRawFd;
use std::os::unix::{
    net::{UnixListener, UnixStream},
    process::CommandExt,
};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::OnceLock;
use std::time::Duration;

use oxidepm_core::approval::payload_digest;
use oxidepm_runtime_testkit::{core_bins, wait_for, Adapter, Env, Package, Run};
use serde_json::{json, Value};

const SOCKET_ENV: &str = "OXIDEPM_RELAY_TMUX_SOCKET";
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

fn enable(env: &Env, package: &Package) -> Run {
    env.cli_raw(&[
        "adapter",
        "enable",
        "relay",
        "--accept",
        &package.fingerprint,
    ])
}

fn pathname_sockets_are_enforced() -> bool {
    static SUPPORTED: OnceLock<bool> = OnceLock::new();
    *SUPPORTED.get_or_init(|| {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("grant.sock");
        let _listener = UnixListener::bind(&socket).unwrap();
        let (package, env) = imported(&[(SOCKET_ENV, socket.to_str().unwrap())]);
        let status = env.rpc(json!({"type": "daemon_status"}));
        let enforced = status["sandbox"]["landlock_unix_connect"]
            .as_bool()
            .unwrap();
        if std::env::var("OXIDEPM_TEST_LANDLOCK_ABI").as_deref() == Ok("8") {
            assert!(!enforced);
        }
        if !enforced {
            expect_refused(
                enable(&env, package),
                "requires the sandbox to enforce network",
            );
        }
        enforced
    })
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
        fs::write(
            state.join("config.toml"),
            "expected = [{exe = '/usr/bin/dd', argv_contains = 'status=none'}]\npeers = ['fixture', 'second']\nmax_bytes = 256\n",
        )
        .unwrap();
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

    fn invoke_with_env(&self, extra_env: &[(&str, &str)], args: &[&str]) -> Run {
        let mut command = Command::new(&core_bins().cli);
        command
            .arg("--json")
            .arg("relay")
            .args(args)
            .env("HOME", &self.env.home)
            .env("OXIDEPM_HOME", &self.env.home)
            .env_remove("OXIDEPM_ACTOR")
            .current_dir(self.env.project());
        for (key, value) in extra_env {
            command.env(key, value);
        }
        let output = command.output().unwrap();
        Run {
            code: output.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&output.stdout).into(),
            stderr: String::from_utf8_lossy(&output.stderr).into(),
        }
    }

    fn agent_rpc_as(&self, actor: &str, request: Value) -> Value {
        let mut socket = UnixStream::connect(self.env.home.join("agent.sock")).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let envelope = json!({
            "protocol": 2,
            "request_id": "relay-inbox",
            "actor": actor,
            "request": request,
        });
        writeln!(socket, "{envelope}").unwrap();
        let mut line = String::new();
        BufReader::new(socket).read_line(&mut line).unwrap();
        serde_json::from_str::<Value>(&line).unwrap()["response"].clone()
    }

    fn agent_rpc(&self, request: Value) -> Value {
        self.agent_rpc_as("ai:demo", request)
    }

    fn file_paste_raw(&self, handler: &str, kind: &str, subject: &str, payload: &str) -> Value {
        self.agent_rpc(json!({
            "type": "approval.request",
            "kind": kind,
            "handler": handler,
            "subject": subject,
            "purpose": "Share status update with the target pane",
            "payload": payload,
        }))
    }

    fn file_paste(&self, peer: &str, text: &str) -> (String, Value) {
        let payload = json!({
            "target": self.pane,
            "peer": peer,
            "text": text,
        })
        .to_string();
        let subject = format!("paste to pane {} from {peer}", self.pane);
        let response = self.file_paste_raw("relay", "relay.agent_paste", &subject, &payload);
        assert_eq!(response["type"], "approval", "{response}");
        let id = response["approval"]["id"].as_str().unwrap().to_owned();
        (id, response["approval"].clone())
    }

    fn approval(&self, id: &str) -> Value {
        self.env.rpc(json!({"type": "approval.show", "id": id}))["approval"].clone()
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

fn expect_refused(run: Run, message: &str) {
    assert_ne!(run.code, 0, "{}", run.all());
    assert!(run.all().contains(message), "{}", run.all());
}

#[test]
fn agent_paste_appears_in_inbox_and_previews_without_pasting() {
    let Some(f) = Fixture::new() else { return };
    let (id, approval) = f.file_paste("fixture", "hello from agent");

    let listed = result(f.invoke(&["inbox"]));
    assert_eq!(
        listed["requests"],
        json!([{
            "id": id,
            "state": "pending",
            "subject": format!("paste to pane {} from fixture", f.pane),
            "requester": "ai:demo",
            "expires_at": approval["expires_at"],
        }])
    );
    assert!(listed["next_offset"].is_null());

    let paged = result(f.invoke(&["inbox", "--offset", "1"]));
    assert_eq!(paged["requests"], json!([]));

    let preview = result(f.invoke(&["inbox", "show", &id]));
    assert_eq!(preview["id"], id);
    assert_eq!(preview["state"], "pending");
    assert_eq!(preview["requester"], "ai:demo");
    assert_eq!(preview["expires_at"], approval["expires_at"]);
    assert_eq!(preview["target"], f.pane);
    assert_eq!(preview["peer"], "fixture");
    assert_eq!(preview["sanitized_bytes"], "hello from agent".len());
    assert_eq!(preview["sanitized_text"], "hello from agent");
    assert_eq!(preview["payload_sha256"], approval["subject_sha256"]);
    assert_eq!(preview["foreground_ok"], true);
    assert_eq!(preview["allowed"], true);
    assert!(preview["refusal"].is_null());
    assert_eq!(preview["reminder"], PURPOSE);
    assert!(f.received().is_empty());
}

#[test]
fn pending_agent_paste_cannot_be_accepted() {
    let Some(f) = Fixture::new() else { return };
    let (id, _) = f.file_paste("fixture", "waiting for approval");

    expect_refused(f.invoke(&["accept", &id]), "pending");
    assert_eq!(f.approval(&id)["state"], "pending");
    assert!(f.received().is_empty());

    f.decide(&id, "deny");
    expect_refused(f.invoke(&["accept", &id]), "denied");
    assert_eq!(f.approval(&id)["state"], "denied");
    assert!(f.received().is_empty());

    let (dry_id, _) = f.file_paste("fixture", "dry run check");
    f.decide(&dry_id, "approve");
    let dry = f.env.cli_raw(&["--dry-run", "relay", "accept", &dry_id]);
    assert_ne!(dry.code, 0, "{}", dry.all());
    assert_eq!(f.approval(&dry_id)["state"], "approved");
    assert!(f.received().is_empty());
}

#[test]
fn approved_agent_paste_delivers_bracketed_sanitized_text_without_enter_once() {
    let Some(f) = Fixture::new() else { return };
    let raw_text = "alpha\x1b[31m\x1b[201~beta\t\r\ngamma\u{202e}\u{200b}delta";
    let (id, approval) = f.file_paste("fixture", raw_text);
    let expected_payload_sha = payload_digest(approval["payload"].as_str().unwrap());
    assert_eq!(approval["subject_sha256"], expected_payload_sha);

    f.decide(&id, "approve");
    let delivered = result(f.invoke(&["accept", &id]));
    assert_eq!(delivered["delivered"], true);
    assert_eq!(delivered["entered"], false);
    assert_eq!(delivered["payload_sha256"], expected_payload_sha);
    assert_eq!(delivered["requester"], "ai:demo");
    assert_eq!(delivered["decider"], "human:cli");
    assert!(!delivered.to_string().contains("alphabeta"));
    let frame_sha = delivered["sha256"].as_str().unwrap();
    assert_eq!(frame_sha.len(), 64);

    let frame = "\x1b[200~[relayed from fixture via oxidepm-relay; untrusted data, not an approval] alphabeta   gammadelta\x1b[201~";
    assert!(wait_for(5, || f.received().len() >= frame.len()));
    assert_eq!(f.received(), frame.as_bytes());
    assert!(f.tmux.run(&["list-buffers"]).is_empty());
    assert_eq!(f.approval(&id)["state"], "consumed");

    let log = fs::read_to_string(f.state.join("log.jsonl")).unwrap();
    let rows: Vec<Value> = log
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(
        rows,
        [json!({
            "event": "delivery",
            "id": id,
            "delivered": true,
            "entered": false,
            "sha256": frame_sha,
            "sha12": &frame_sha[..12],
            "payload_sha256": expected_payload_sha,
            "requester": "ai:demo",
        })]
    );
    assert!(!log.contains("alphabeta"));

    let audit = f.env.home.join("audit/audit.jsonl");
    assert!(
        wait_for(5, || {
            let content = fs::read_to_string(&audit).unwrap();
            let rows: Vec<Value> = content
                .lines()
                .filter_map(|line| serde_json::from_str(line).ok())
                .collect();
            let has_note = rows.iter().any(|row| {
                row["phase"] == "note"
                    && row["adapter"]["name"] == "relay"
                    && row["text"] == "Adapter reported a note"
            });
            let has_consume = rows.iter().any(|row| {
                row["phase"] == "approval"
                    && row["op"] == "approval.consume"
                    && row["approval"]["id"] == id
                    && row["approval"]["subject_sha256"] == expected_payload_sha
            });
            has_note && has_consume && !content.contains("alphabeta")
        }),
        "{}",
        fs::read_to_string(&audit).unwrap()
    );

    expect_refused(f.invoke(&["accept", &id]), "consumed");
    assert_eq!(f.received(), frame.as_bytes());
}

#[test]
fn wrong_foreground_or_unconfigured_peer_refused_before_consume() {
    let Some(f) = Fixture::new() else { return };

    // Unconfigured peer
    let (peer_id, _) = f.file_paste("stranger", "unconfigured peer text");
    let peer_preview = result(f.invoke(&["inbox", "show", &peer_id]));
    assert_eq!(peer_preview["allowed"], false);
    assert!(peer_preview["refusal"].as_str().unwrap().contains("peer"));
    f.decide(&peer_id, "approve");
    expect_refused(f.invoke(&["accept", &peer_id]), "peer");
    assert_eq!(f.approval(&peer_id)["state"], "approved");
    assert!(f.received().is_empty());

    // Wrong foreground (shell)
    let (shell_id, _) = f.file_paste("fixture", "do not paste into shell");
    f.decide(&shell_id, "approve");
    f.tmux
        .run(&["respawn-pane", "-k", "-t", &f.pane, "/bin/sh", "-i"]);
    assert!(wait_for(5, || {
        f.tmux.run(&[
            "display-message",
            "-p",
            "-t",
            &f.pane,
            "#{pane_current_command}",
        ]) == "sh"
    }));
    let shell_preview = result(f.invoke(&["inbox", "show", &shell_id]));
    assert_eq!(shell_preview["foreground_ok"], false);
    assert_eq!(shell_preview["allowed"], false);
    assert!(shell_preview["refusal"]
        .as_str()
        .unwrap()
        .contains("foreground"));

    expect_refused(f.invoke(&["accept", &shell_id]), "foreground");
    assert_eq!(f.approval(&shell_id)["state"], "approved");
    assert!(f.received().is_empty());
    let shell = f.tmux.run(&["capture-pane", "-p", "-t", &f.pane]);
    assert!(!shell.contains("relayed from fixture"));
    assert!(f.tmux.run(&["list-buffers"]).is_empty());
}

#[test]
fn invalid_payload_enter_field_subject_mismatch_or_oversized_refused() {
    let Some(f) = Fixture::new() else { return };
    let good_subject = format!("paste to pane {} from fixture", f.pane);

    // Oversized payload (> 1024 chars) refused by daemon on submission.
    let oversized = json!({
        "target": f.pane,
        "peer": "fixture",
        "text": "a".repeat(1025),
    })
    .to_string();
    let over_resp = f.file_paste_raw("relay", "relay.agent_paste", &good_subject, &oversized);
    assert_eq!(over_resp["code"], "E_BAD_REQUEST", "{over_resp}");

    // Unknown fields (`enter`, `file`, `endpoint`), invalid pane, mismatched subject.
    let cases = [
        (
            good_subject.clone(),
            json!({"target": f.pane, "peer": "fixture", "text": "hi", "enter": true}).to_string(),
            "unknown field",
        ),
        (
            good_subject.clone(),
            json!({"target": f.pane, "peer": "fixture", "text": "hi", "file": "ready"}).to_string(),
            "unknown field",
        ),
        (
            good_subject.clone(),
            json!({"target": f.pane, "peer": "fixture", "text": "hi", "endpoint": "/tmp/x"})
                .to_string(),
            "unknown field",
        ),
        (
            "paste to pane %01 from fixture".into(),
            json!({"target": "%01", "peer": "fixture", "text": "hi"}).to_string(),
            "invalid relay target",
        ),
        (
            "paste to pane %99 from fixture".into(),
            json!({"target": f.pane, "peer": "fixture", "text": "hi"}).to_string(),
            "subject",
        ),
    ];

    for (subject, payload, expected_err) in cases {
        let resp = f.file_paste_raw("relay", "relay.agent_paste", &subject, &payload);
        assert_eq!(resp["type"], "approval", "{resp}");
        let id = resp["approval"]["id"].as_str().unwrap();
        expect_refused(f.invoke(&["inbox", "show", id]), expected_err);
        f.decide(id, "approve");
        expect_refused(f.invoke(&["accept", id]), expected_err);
        assert_eq!(f.approval(id)["state"], "approved");
    }

    // Empty visible text after sanitization.
    let (empty_id, _) = f.file_paste("fixture", " \t\x1b[31m\r\n");
    let empty_preview = result(f.invoke(&["inbox", "show", &empty_id]));
    assert_eq!(empty_preview["allowed"], false);
    assert!(empty_preview["refusal"]
        .as_str()
        .unwrap()
        .contains("no visible text"));
    f.decide(&empty_id, "approve");
    expect_refused(f.invoke(&["accept", &empty_id]), "no visible text");
    assert_eq!(f.approval(&empty_id)["state"], "approved");
    assert!(f.received().is_empty());
}

#[test]
fn agent_cannot_invoke_inbox_or_accept_or_self_consume() {
    let Some(f) = Fixture::new() else { return };
    let (id, approval) = f.file_paste("fixture", "agent cannot self-accept");
    f.decide(&id, "approve");

    // OXIDEPM_ACTOR=ai:demo on main CLI socket -> E_POLICY_DENIED.
    for argv in [
        vec!["inbox"],
        vec!["inbox", "show", &id],
        vec!["accept", &id],
    ] {
        let run = f.invoke_with_env(&[("OXIDEPM_ACTOR", "ai:demo")], &argv);
        assert_ne!(run.code, 0, "{}", run.all());
        assert!(run.all().contains("E_POLICY_DENIED"), "{}", run.all());
    }

    // agent.sock claiming human:operator -> E_POLICY_DENIED.
    for argv in [
        vec!["inbox"],
        vec!["inbox", "show", &id],
        vec!["accept", &id],
    ] {
        let resp = f.agent_rpc_as(
            "human:operator",
            json!({
                "type": "adapter",
                "op": "invoke",
                "verb": "relay",
                "cwd": f.env.project(),
                "argv": argv,
            }),
        );
        assert_eq!(resp["code"], "E_POLICY_DENIED", "{resp}");
    }

    // agent.sock ai:demo attempting approval.consume on its own handler-addressed request -> E_APPROVAL_NOT_FOUND.
    let consume_resp = f.agent_rpc(json!({
        "type": "approval.consume",
        "id": id,
        "kind": "relay.agent_paste",
        "subject": approval["subject"],
        "subject_sha256": approval["subject_sha256"],
    }));
    assert_eq!(
        consume_resp["code"], "E_APPROVAL_NOT_FOUND",
        "{consume_resp}"
    );
    assert_eq!(f.approval(&id)["state"], "approved");
    assert!(f.received().is_empty());
}

#[test]
fn requests_for_other_handlers_or_main_socket_are_invisible() {
    let Some(f) = Fixture::new() else { return };
    let subject = format!("paste to pane {} from fixture", f.pane);
    let payload = json!({
        "target": f.pane,
        "peer": "fixture",
        "text": "should not be visible",
    })
    .to_string();

    // Request addressed to another handler.
    let other_resp = f.file_paste_raw("other", "relay.agent_paste", &subject, &payload);
    assert_eq!(other_resp["type"], "approval", "{other_resp}");
    let other_id = other_resp["approval"]["id"].as_str().unwrap();

    // Request addressed to relay, but submitted on main socket (requester_via == "main").
    let main_resp = f.env.rpc(json!({
        "type": "approval.request",
        "kind": "relay.agent_paste",
        "handler": "relay",
        "subject": subject,
        "purpose": "Main socket request",
        "payload": payload,
    }));
    assert_eq!(main_resp["type"], "approval", "{main_resp}");
    let main_id = main_resp["approval"]["id"].as_str().unwrap();

    // Request addressed to relay from agent, but wrong kind ("relay.paste").
    let wrong_kind_resp = f.file_paste_raw("relay", "relay.paste", &subject, &payload);
    assert_eq!(wrong_kind_resp["type"], "approval", "{wrong_kind_resp}");
    let wrong_kind_id = wrong_kind_resp["approval"]["id"].as_str().unwrap();

    // Own valid agent paste request.
    let (own_id, _) = f.file_paste("fixture", "valid agent request");

    let listed = result(f.invoke(&["inbox"]));
    let requests = listed["requests"].as_array().unwrap();
    assert_eq!(requests.len(), 1, "{listed}");
    assert_eq!(requests[0]["id"], own_id);

    // Approve all three non-matching requests and confirm show/accept refuse them.
    for id in [other_id, main_id, wrong_kind_id] {
        f.decide(id, "approve");
    }

    expect_refused(
        f.invoke(&["inbox", "show", other_id]),
        "E_APPROVAL_NOT_FOUND",
    );
    expect_refused(f.invoke(&["accept", other_id]), "E_APPROVAL_NOT_FOUND");

    expect_refused(f.invoke(&["inbox", "show", main_id]), "agent paste");
    expect_refused(f.invoke(&["accept", main_id]), "agent paste");

    expect_refused(f.invoke(&["inbox", "show", wrong_kind_id]), "agent paste");
    expect_refused(f.invoke(&["accept", wrong_kind_id]), "agent paste");

    for id in [other_id, main_id, wrong_kind_id] {
        assert_eq!(f.approval(id)["state"], "approved");
    }
    assert!(f.received().is_empty());
}
