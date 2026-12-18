use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use oxidepm_adapter_kit::{scrub::digest_hex, state::StateDir};
use oxidepm_time::{SignedDuration, Timestamp};
use serde_json::{json, Value};

const APPROVAL_ID: &str = "apr_00000000000000000000000000000001";
const ARGUMENT: &str = "private-argument";

struct Fixture {
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    state: tempfile::TempDir,
    approval: Value,
    requests: Vec<Value>,
    notes: Vec<String>,
    stdout: String,
}

impl Fixture {
    fn new() -> Self {
        let state = tempfile::tempdir().unwrap();
        StateDir::open(state.path()).unwrap().write_private(
            "commands.json",
            json!({"grantee":"operator","commands":[
                {"id":"REPORT","program":"/opt/fixture/report","args":[ARGUMENT],"run_as":"root"},
                {"id":"OTHER","program":"/opt/fixture/other","args":["check"],"run_as":"root"}
            ]}).to_string().as_bytes(),
        ).unwrap();
        let mut child = Command::new(env!("CARGO_BIN_EXE_oxidepm-privilege-rules"))
            .env_clear()
            .env("OXIDEPM_ADAPTER_PROTOCOLS", "1")
            .env("PATH", state.path())
            .env("HOME", state.path())
            .env("OXIDEPM_HOME", state.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut fixture = Self {
            input: child.stdin.take().unwrap(),
            output: BufReader::new(child.stdout.take().unwrap()),
            child,
            state,
            approval: Value::Null,
            requests: Vec::new(),
            notes: Vec::new(),
            stdout: String::new(),
        };
        fixture.send(
            &json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
                "protocols":[1],"host":{"name":"oxidepmd","version":"0.5.0"},
                "adapter":{"name":"privilege-rules","version":"0.5.0"},"kind":"service",
                "grant":{"level":"read","scope":"opted-in"},
                "paths":{"state":fixture.state.path()},
                "limits":{"max_line":262144,"max_in_flight":32,"event_queue":1024}
            }}),
        );
        assert_eq!(fixture.receive()["result"]["protocol"], 1);
        let expires = (Timestamp::now() + SignedDuration::from_hours(1)).rfc3339_plus00();
        fixture.ok(&[
            "add",
            "REPORT",
            "--tag",
            "daily",
            "--reason",
            "Sample report",
            "--expires",
            &expires,
        ]);
        fixture
    }

    fn receipt(&self) -> Vec<u8> {
        fs::read(self.state.path().join("receipt.json")).unwrap()
    }

    fn send(&mut self, frame: &Value) {
        writeln!(self.input, "{frame}").unwrap();
        self.input.flush().unwrap();
    }

    fn receive(&mut self) -> Value {
        let mut line = String::new();
        assert_ne!(self.output.read_line(&mut line).unwrap(), 0);
        serde_json::from_str(&line).unwrap()
    }

    fn request(&mut self, request: &Value) -> Value {
        self.requests.push(request.clone());
        match request["type"].as_str().unwrap() {
            "approval.request" => {
                let now = Timestamp::now();
                self.approval = json!({
                    "id":APPROVAL_ID,"requester":"adapter:privilege-rules","requester_via":"adapter",
                    "kind":request["kind"],"subject":request["subject"],"purpose":request["purpose"],
                    "subject_sha256":request["subject_sha256"],"state":"pending",
                    "created_at":now,"expires_at":now + SignedDuration::from_mins(10)
                });
            }
            "approval.show" => {}
            "approval.consume" => {
                assert_eq!(self.approval["state"], "approved");
                for field in ["id", "kind", "subject", "subject_sha256"] {
                    assert_eq!(request[field], self.approval[field]);
                }
                self.approval["state"] = json!("consumed");
            }
            "approval.cancel" => {
                assert_eq!(self.approval["state"], "pending");
                self.approval["state"] = json!("cancelled");
            }
            op => panic!("unexpected host request {op}"),
        }
        json!({"response":{"type":"approval","approval":self.approval}})
    }

    fn invoke(&mut self, argv: &[&str], class: &str) -> Value {
        self.stdout.clear();
        self.send(
            &json!({"jsonrpc":"2.0","id":2,"method":"command.invoke","params":{
                "verb":"privilege-rules","argv":argv,"cwd":"/","dry_run":false,
                "actor":{"class":class,"label":"fixture"},"tty":false
            }}),
        );
        loop {
            let frame = self.receive();
            let result = match frame["method"].as_str() {
                Some("invoke.output") => {
                    if frame["params"]["stream"] == "stdout" {
                        self.stdout
                            .push_str(frame["params"]["text"].as_str().unwrap());
                    }
                    continue;
                }
                Some("host.request") => self.request(&frame["params"]["request"]),
                Some("host.audit_note") => {
                    self.notes
                        .push(frame["params"]["text"].as_str().unwrap().into());
                    json!({})
                }
                None if frame["id"] == 2 => return frame["result"].clone(),
                _ => panic!("unexpected adapter frame: {frame}"),
            };
            self.send(&json!({"jsonrpc":"2.0","id":frame["id"],"result":result}));
        }
    }

    fn ok(&mut self, args: &[&str]) -> Value {
        let reply = self.invoke(args, "human");
        assert_eq!(reply["exit_code"], 0, "{reply}");
        reply["result"].clone()
    }

    fn refuses(&mut self, args: &[&str], code: &str) {
        let reply = self.invoke(args, "human");
        assert_eq!(reply["exit_code"], 1, "{reply}");
        assert_eq!(reply["result"]["code"], code, "{reply}");
        assert!(self.stdout.is_empty());
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn request_binds_the_generated_digest() {
    let mut fixture = Fixture::new();
    let requested = fixture.ok(&["request", "--purpose", "Install report"]);
    let bytes = fs::read(requested["path"].as_str().unwrap()).unwrap();
    assert_eq!(requested["sha256"], digest_hex(&bytes));
    assert_eq!(fixture.approval["subject_sha256"], requested["sha256"]);
    assert_eq!(fixture.approval["requester"], "adapter:privilege-rules");
    assert_eq!(fixture.approval["kind"], "privilege.rules");
    assert_eq!(fixture.approval["subject"], "1 rules for operator");
    assert_eq!(fixture.approval["purpose"], "Install report");
    assert_eq!(fixture.requests[0]["ttl_secs"], 600);
    assert!(fixture
        .stdout
        .contains(&format!("oxidepm approvals approve {APPROVAL_ID}")));
}

#[test]
fn check_requires_an_approved_unchanged_request() {
    let mut fixture = Fixture::new();
    fixture.ok(&["request"]);
    let before = fixture.receipt();
    fixture.refuses(&["check", APPROVAL_ID], "approval_required");
    assert_eq!(fixture.approval["state"], "pending");
    fixture.approval["state"] = json!("approved");
    fixture.approval["requester"] = json!("adapter:other");
    fixture.refuses(&["check", APPROVAL_ID], "approval_unavailable");
    assert_eq!(fixture.receipt(), before);
    fixture.approval["requester"] = json!("adapter:privilege-rules");
    assert_eq!(fixture.ok(&["check", APPROVAL_ID])["validation"], "checked");
}

#[test]
fn changing_rules_after_request_voids_it() {
    for state in ["pending", "approved"] {
        let mut fixture = Fixture::new();
        fixture.ok(&["request"]);
        let before = fixture.receipt();
        fixture.approval["state"] = json!(state);
        fixture.ok(&["remove", "REPORT"]);
        fixture.refuses(&["check", APPROVAL_ID], "changed_rules");
        assert_eq!(
            fixture.approval["state"],
            if state == "pending" {
                "cancelled"
            } else {
                "consumed"
            }
        );
        assert_eq!(fixture.receipt(), before);
    }
}

#[test]
fn broken_generated_file_is_flagged_by_the_shape_guard() {
    let mut fixture = Fixture::new();
    let requested = fixture.ok(&["request"]);
    let before = fixture.receipt();
    fs::write(requested["path"].as_str().unwrap(), b"not a rule\n").unwrap();
    fixture.approval["state"] = json!("approved");
    fixture.refuses(&["check", APPROVAL_ID], "invalid_rule_file");
    assert_eq!(fixture.approval["state"], "consumed");
    assert_eq!(fixture.receipt(), before);
}

#[test]
fn install_block_names_exact_path_and_never_runs_it() {
    let mut fixture = Fixture::new();
    let requested = fixture.ok(&["request"]);
    fixture.approval["state"] = json!("approved");
    let checked = fixture.ok(&["check", APPROVAL_ID]);
    let path = Path::new(checked["path"].as_str().unwrap());
    assert!(path.is_absolute() && path.starts_with(fixture.state.path()));
    assert!(fixture
        .stdout
        .starts_with(&format!("sudo visudo -cf '{}'", path.display())));
    assert!(fixture.stdout.contains(&format!(
        "sudo install -o root -g root -m 0440 '{}' /etc/sudoers.d/50-oxidepm-operator",
        path.display()
    )));
    assert!(fixture.stdout.contains("sudo visudo -c"));
    assert!(fixture
        .stdout
        .contains("sudo sha256sum /etc/sudoers.d/50-oxidepm-operator"));
    assert!(fixture
        .stdout
        .contains("paste the digest into: oxidepm privilege-rules attest HEX"));
    assert!(fixture.stdout.contains("Soonest expiry"));
    assert_eq!(requested["sha256"], digest_hex(&fs::read(path).unwrap()));
    let receipt: Value =
        serde_json::from_slice(&fs::read(fixture.state.path().join("receipt.json")).unwrap())
            .unwrap();
    assert_eq!(receipt["checked"]["digest"], requested["sha256"]);
    assert!(receipt["checked"]["at"].is_string());
}

#[test]
fn approval_is_single_use() {
    let mut fixture = Fixture::new();
    fixture.ok(&["request"]);
    fixture.approval["state"] = json!("approved");
    fixture.ok(&["check", APPROVAL_ID]);
    fixture.refuses(&["check", APPROVAL_ID], "approval_required");
    assert_eq!(
        fixture
            .requests
            .iter()
            .filter(|request| request["type"] == "approval.consume")
            .count(),
        1
    );
}

#[test]
fn expired_approval_is_refused() {
    let mut fixture = Fixture::new();
    fixture.ok(&["request"]);
    let before = fixture.receipt();
    fixture.approval["state"] = json!("expired");
    fixture.refuses(&["check", APPROVAL_ID], "approval_required");
    fixture.approval["state"] = json!("approved");
    fixture.approval["expires_at"] = json!(Timestamp::now() - SignedDuration::from_secs(1));
    fixture.refuses(&["check", APPROVAL_ID], "approval_required");
    assert_eq!(fixture.receipt(), before);
}

#[test]
fn ai_actor_is_refused() {
    let mut fixture = Fixture::new();
    for args in [
        &["proposals"][..],
        &["adopt", "report", "--tag", "sample"],
        &["request"],
        &["check", APPROVAL_ID],
    ] {
        let reply = fixture.invoke(args, "ai");
        assert_eq!(reply["result"]["code"], "human_required");
    }
    assert!(fixture.requests.is_empty());
}

#[test]
fn audit_notes_contain_no_arguments() {
    let mut fixture = Fixture::new();
    let dir = fixture.state.path().join("proposals");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("sample.json"), json!({
        "program":"/opt/fixture/sample","args":[ARGUMENT],"runas":"root","reason":"Example","ttl_hours":1
    }).to_string()).unwrap();
    fixture.ok(&["adopt", "sample", "--tag", "fixture"]);
    let requested = fixture.ok(&["request"]);
    fixture.refuses(&["check", APPROVAL_ID], "approval_required");
    fixture.approval["state"] = json!("approved");
    fixture.ok(&["check", APPROVAL_ID]);
    for event in ["adopt", "request", "check failed", "consume", "check ok"] {
        assert!(
            fixture.notes.iter().any(|note| note.contains(event)),
            "{event}: {:?}",
            fixture.notes
        );
    }
    let prefix = &requested["sha256"].as_str().unwrap()[..12];
    assert!(fixture.notes.iter().any(|note| note.contains(prefix)));
    assert!(fixture.notes.iter().all(|note| !note.contains(ARGUMENT)));
}

#[test]
fn checked_file_passes_visudo() {
    let Some(visudo) = ["/usr/bin/visudo", "/usr/sbin/visudo"]
        .into_iter()
        .find(|path| Path::new(path).is_file())
    else {
        eprintln!("Skipping sudoers syntax check: visudo is unavailable.");
        return;
    };
    let mut fixture = Fixture::new();
    fixture.ok(&["request"]);
    fixture.approval["state"] = json!("approved");
    let checked = fixture.ok(&["check", APPROVAL_ID]);
    let output = Command::new(visudo)
        .env_clear()
        .env("OXIDEPM_ADAPTER_PROTOCOLS", "1")
        .env("HOME", fixture.state.path())
        .args(["-cf", checked["path"].as_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}
