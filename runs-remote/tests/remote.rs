use std::fs::{File, TryLockError};
use std::io;
use std::sync::Mutex;

use async_trait::async_trait;
use oxidepm_adapter_proto::messages::{ActorView, InvokeParams, InvokeResult, OutputStream};
use oxidepm_adapter_runs::record::{State, Store};
use oxidepm_adapter_runs_kit::approval::HostCall;
use oxidepm_adapter_runs_remote::{invoke, SshOutput, SshRunner};
use serde_json::{json, Value};

const ID: &str = "apr_0123456789abcdef0123456789abcdef";
const UNKNOWN: &str = "apr_00000000000000000000000000000000";
const PREVIOUS: &str = "0123456789abcdef0123456789abcdef01234567";

struct Inbox {
    requests: Mutex<Vec<Value>>,
    row: Mutex<Value>,
}

impl Inbox {
    fn new() -> Self {
        Self {
            requests: Mutex::new(Vec::new()),
            row: Mutex::new(Value::Null),
        }
    }

    fn state(&self, state: &str) {
        self.row.lock().unwrap()["state"] = json!(state);
    }
}

impl HostCall for Inbox {
    fn request(&self, request: Value) -> io::Result<Value> {
        self.requests.lock().unwrap().push(request.clone());
        let mut row = self.row.lock().unwrap();
        let error = |code, message| Ok(json!({"type":"error", "code":code, "message":message}));
        match request["type"].as_str().unwrap() {
            "approval.request" => {
                *row = json!({
                    "id": ID,
                    "requester": "adapter:runs-remote",
                    "kind": request["kind"],
                    "subject": request["subject"],
                    "subject_sha256": request["subject_sha256"],
                    "state": "pending",
                });
            }
            "approval.consume" => {
                if request["id"] != row["id"] {
                    return error("E_APPROVAL_NOT_FOUND", "approval not found");
                }
                if row["state"] != "approved" {
                    return error("E_APPROVAL_CONFLICT", "approval is not approved");
                }
                for key in ["kind", "subject", "subject_sha256"] {
                    if request[key] != row[key] {
                        return error("E_APPROVAL_CONFLICT", "action does not match the approval");
                    }
                }
                row["state"] = json!("consumed");
                row["decider"] = json!("human:operator");
            }
            _ => panic!("unexpected host request: {request}"),
        }
        Ok(json!({"type": "approval", "approval": *row}))
    }
}

#[derive(Default)]
struct MockSsh {
    calls: Mutex<Vec<Vec<String>>>,
    fail_command: Option<&'static str>,
    head: Mutex<Option<&'static str>>,
}

impl MockSsh {
    fn commands(&self) -> Vec<String> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .map(|argv| argv.last().unwrap().clone())
            .collect()
    }

    fn writes(&self) -> Vec<String> {
        self.commands()
            .into_iter()
            .filter(|command| {
                !command.ends_with("git rev-parse HEAD")
                    && !command.ends_with("git status --porcelain")
                    && !command.ends_with("git rev-parse --abbrev-ref HEAD")
            })
            .collect()
    }
}

#[async_trait]
impl SshRunner for MockSsh {
    async fn run(&self, argv: &[String]) -> io::Result<SshOutput> {
        self.calls.lock().unwrap().push(argv.to_vec());
        let command = argv.last().unwrap();
        let stdout = if command.ends_with("git rev-parse HEAD") {
            format!("{}\n", self.head.lock().unwrap().unwrap_or(PREVIOUS))
        } else if command.ends_with("git rev-parse --abbrev-ref HEAD") {
            "current\n".into()
        } else {
            String::new()
        };
        let failed = self
            .fail_command
            .is_some_and(|part| command.ends_with(part));
        Ok(SshOutput {
            exit_code: Some(i32::from(failed)),
            stdout,
            stderr: String::new(),
        })
    }
}

struct Rig {
    state: tempfile::TempDir,
    inbox: Inbox,
    ssh: MockSsh,
    runtime: tokio::runtime::Runtime,
}

impl Rig {
    fn new(ssh: MockSsh) -> Self {
        Self {
            state: tempfile::tempdir().unwrap(),
            inbox: Inbox::new(),
            ssh,
            runtime: tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .enable_all()
                .build()
                .unwrap(),
        }
    }

    fn run(&self, args: &[&str]) -> (InvokeResult, Vec<(OutputStream, String)>) {
        self.invoke(args, "human", false)
    }

    fn invoke(
        &self,
        args: &[&str],
        actor: &str,
        dry_run: bool,
    ) -> (InvokeResult, Vec<(OutputStream, String)>) {
        let _guard = self.runtime.enter();
        let mut lines = Vec::new();
        let result = invoke(
            &self.ssh,
            &self.inbox,
            self.state.path(),
            InvokeParams {
                verb: "runs-remote".into(),
                argv: args.iter().map(|arg| (*arg).into()).collect(),
                cwd: "/local".into(),
                dry_run,
                actor: ActorView {
                    class: actor.into(),
                    label: "operator".into(),
                },
                tty: false,
            },
            &mut |stream, line| lines.push((stream, line.to_string())),
        );
        (result, lines)
    }

    fn approve(&self, deploy: &[&str]) {
        let (reply, _) = self.run(&[deploy, &["--request"]].concat());
        assert_eq!(reply.exit_code, 0, "{reply:?}");
        self.inbox.state("approved");
    }

    fn no_records(&self) {
        assert!(!self.state.path().join("runs/records.jsonl").exists());
    }
}

fn plan_args() -> [&'static str; 12] {
    [
        "deploy",
        "Ops@remote.example",
        "--cwd",
        "/srv/my repo",
        "--branch",
        "release",
        "--restart",
        "web",
        "--post",
        "make build",
        "--remote-bin",
        "/opt/bin/oxidepm",
    ]
}

fn planned_commands() -> [&'static str; 3] {
    [
        "cd '/srv/my repo' && git pull origin -- 'release'",
        "cd '/srv/my repo' && make build",
        "'/opt/bin/oxidepm' restart 'web'",
    ]
}

#[test]
fn deploy_defaults_to_printing_the_plan_without_ssh() {
    let rig = Rig::new(MockSsh::default());
    let (reply, lines) = rig.run(&plan_args());
    assert_eq!(reply.exit_code, 0, "{reply:?}");
    let data = reply.result.unwrap();
    assert_eq!(data["dry_run"], true);
    assert_eq!(data["cwd"], "/srv/my repo");
    assert_eq!(data["restart"], "web");
    assert_eq!(data["previous_commit"], Value::Null);
    assert_eq!(data["plan_digest"].as_str().unwrap().len(), 64);
    assert_eq!(
        data["steps"]
            .as_array()
            .unwrap()
            .iter()
            .map(|step| step["command"].as_str().unwrap())
            .collect::<Vec<_>>(),
        planned_commands(),
    );
    assert!(lines
        .iter()
        .any(|(_, line)| line.contains(data["plan_digest"].as_str().unwrap())));
    assert!(lines
        .iter()
        .any(|(_, line)| line == "dry run (default); add --request"));
    assert!(rig.ssh.commands().is_empty());
    assert!(rig.inbox.requests.lock().unwrap().is_empty());
    rig.no_records();
}

#[test]
fn requesting_approval_only_reads_the_remote_and_requests_once() {
    let rig = Rig::new(MockSsh::default());
    let (reply, lines) = rig.run(&[&plan_args()[..], &["--request"]].concat());
    assert_eq!(reply.exit_code, 0, "{reply:?}");
    let data = reply.result.unwrap();
    let requests = rig.inbox.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0]["type"], "approval.request");
    assert_eq!(requests[0]["kind"], "runs.deploy");
    assert_eq!(
        requests[0]["subject"],
        "deploy Ops@remote.example /srv/my repo"
    );
    assert_eq!(requests[0]["subject_sha256"], data["plan_digest"]);
    assert_eq!(data["previous_commit"], PREVIOUS);
    assert_eq!(data["approval_id"], ID);
    assert!(lines
        .iter()
        .any(|(_, line)| line.contains(&format!("oxidepm approvals approve {ID}"))));
    assert!(lines
        .iter()
        .any(|(_, line)| line.contains(&format!("--approval {ID}"))));
    let commands = rig.ssh.commands();
    assert!(commands[0].ends_with("git rev-parse HEAD"));
    assert!(commands[1].ends_with("git status --porcelain"));
    assert!(rig.ssh.writes().is_empty());
    rig.no_records();
}

#[test]
fn unknown_expired_and_consumed_approvals_start_no_writes() {
    for (id, state) in [(UNKNOWN, "approved"), (ID, "expired"), (ID, "consumed")] {
        let rig = Rig::new(MockSsh::default());
        rig.approve(&plan_args());
        rig.inbox.state(state);
        let (reply, _) = rig.run(&[&plan_args()[..], &["--approval", id]].concat());
        assert_ne!(reply.exit_code, 0, "{reply:?}");
        let requests = rig.inbox.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[1]["type"], "approval.consume");
        assert!(rig.ssh.writes().is_empty());
        rig.no_records();
    }
}

#[test]
fn a_changed_branch_or_commit_needs_its_own_approval() {
    for change_branch in [true, false] {
        let rig = Rig::new(MockSsh::default());
        rig.approve(&plan_args());
        let mut args = plan_args();
        if change_branch {
            args[5] = "other";
        } else {
            *rig.ssh.head.lock().unwrap() = Some("1123456789abcdef0123456789abcdef01234567");
        }
        let (reply, _) = rig.run(&[&args[..], &["--approval", ID]].concat());
        assert_ne!(reply.exit_code, 0, "{reply:?}");
        assert_eq!(rig.inbox.row.lock().unwrap()["state"], "approved");
        assert!(rig.ssh.writes().is_empty());
        rig.no_records();
    }
}

#[test]
fn approved_deploy_writes_one_run_with_the_previous_commit() {
    let rig = Rig::new(MockSsh::default());
    rig.approve(&plan_args());
    let (reply, _) = rig.run(&[&plan_args()[..], &["--approval", ID]].concat());
    assert_eq!(reply.exit_code, 0, "{reply:?}");
    assert_eq!(reply.result.unwrap()["previous_commit"], PREVIOUS);
    assert_eq!(rig.ssh.writes(), planned_commands());
    assert_eq!(rig.inbox.row.lock().unwrap()["state"], "consumed");
    let store = Store::open(rig.state.path()).unwrap();
    let runs = store.runs(None).unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].state, State::Passed);
    assert_eq!(runs[0].run.verb, "runs-remote-deploy");
    assert_eq!(runs[0].run.campaign, "deploy-ops-remote-example");
    assert_eq!(runs[0].run.source_id.as_deref(), Some(PREVIOUS));
    assert_eq!(runs[0].detail["previous_commit"], PREVIOUS);
    assert!(store.verify().unwrap() > 0);
}

#[test]
fn a_failed_step_stops_and_records_a_manual_recovery_command() {
    let rig = Rig::new(MockSsh {
        fail_command: Some("make build"),
        ..MockSsh::default()
    });
    rig.approve(&plan_args());
    let (reply, lines) = rig.run(&[&plan_args()[..], &["--approval", ID]].concat());
    assert_ne!(reply.exit_code, 0);
    assert_eq!(rig.ssh.writes(), &planned_commands()[..2]);
    let result = reply.result.unwrap();
    assert_eq!(result["previous_commit"], PREVIOUS);
    assert!(lines
        .iter()
        .any(|(stream, line)| *stream == OutputStream::Stderr
            && line.contains(&format!("git reset --keep {PREVIOUS}"))));
    let runs = Store::open(rig.state.path()).unwrap().runs(None).unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].state, State::Failed);
    assert_eq!(runs[0].detail["previous_commit"], PREVIOUS);
}

#[test]
fn non_human_and_dry_run_approval_calls_are_refused_before_ssh() {
    let rig = Rig::new(MockSsh::default());
    for mode in [&["--request"][..], &["--approval", ID][..]] {
        let args = [&plan_args()[..], mode].concat();
        for (actor, dry_run, reason) in [
            ("ai", false, "only a person"),
            ("human", true, "live invocation"),
        ] {
            let (reply, _) = rig.invoke(&args, actor, dry_run);
            assert_ne!(reply.exit_code, 0);
            assert!(
                reply.result.unwrap()["error"]
                    .as_str()
                    .unwrap()
                    .contains(reason),
                "{actor}, dry_run={dry_run}"
            );
        }
    }
    let (reply, _) = rig.invoke(&plan_args(), "human", true);
    assert_eq!(reply.exit_code, 0, "{reply:?}");
    assert!(rig.ssh.commands().is_empty());
    assert!(rig.inbox.requests.lock().unwrap().is_empty());
    rig.no_records();
}

#[test]
fn an_option_like_host_is_refused() {
    let rig = Rig::new(MockSsh::default());
    let (reply, _) = rig.run(&["deploy", "--request", "--", "-remote"]);
    assert_eq!(reply.exit_code, 2);
    assert!(reply.result.unwrap()["error"]
        .as_str()
        .unwrap()
        .contains("Invalid SSH host"));
    assert!(rig.ssh.commands().is_empty());
    assert!(rig.inbox.requests.lock().unwrap().is_empty());
}

#[test]
fn a_concurrent_deploy_leaves_its_approval_unclaimed() {
    let rig = Rig::new(MockSsh::default());
    let args = plan_args();
    rig.approve(&args);
    let previous_reads = rig.ssh.commands();
    let lock = File::open(rig.state.path()).unwrap();
    lock.try_lock().unwrap();

    let approved = [&args[..], &["--approval", ID]].concat();
    let (busy, _) = rig.run(&approved);
    assert_eq!(busy.exit_code, 1);
    assert_eq!(
        busy.result.unwrap()["error"],
        "another deployment is active"
    );
    assert_eq!(rig.ssh.commands(), previous_reads);
    assert_eq!(rig.inbox.row.lock().unwrap()["state"], "approved");
    rig.no_records();

    // A child spawned by another test can inherit the lock until it execs.
    drop(lock);
    assert!(
        oxidepm_runtime_testkit::wait_for(5, || {
            let probe = File::open(rig.state.path()).unwrap();
            match probe.try_lock() {
                Ok(()) => {
                    probe.unlock().unwrap();
                    true
                }
                Err(TryLockError::WouldBlock) => false,
                Err(TryLockError::Error(error)) => {
                    panic!("could not check deployment lock: {error}")
                }
            }
        }),
        "deployment lock stayed busy after release"
    );
    let (passed, _) = rig.run(&approved);
    assert_eq!(passed.exit_code, 0, "{passed:?}");
}

#[test]
fn requesting_without_a_branch_uses_the_current_remote_branch() {
    let rig = Rig::new(MockSsh::default());
    let args = ["deploy", "myhost"];
    let (preview, _) = rig.run(&args);
    let preview = preview.result.unwrap();
    assert_eq!(preview["branch"], "<current branch>");
    assert_eq!(
        preview["steps"][0]["command"],
        "git rev-parse --abbrev-ref HEAD"
    );
    assert!(rig.ssh.commands().is_empty());

    let (request, _) = rig.run(&[&args[..], &["--request"]].concat());
    assert_eq!(request.exit_code, 0);
    let plan = request.result.unwrap();
    assert_eq!(plan["branch"], "current");
    assert_eq!(plan["steps"][0]["command"], "git pull origin -- 'current'");
    assert_eq!(rig.ssh.commands().len(), 3);
    assert!(rig.ssh.writes().is_empty());
}

#[test]
fn diff_uses_the_explicit_fake_ssh_program() {
    let rig = Rig::new(MockSsh::default());
    let tools = oxidepm_adapter_runs_remote::Tools {
        ssh: oxidepm_runtime_testkit::fixtures::runs_fixture("fake-ssh"),
    };
    let _guard = rig.runtime.enter();
    let reply = invoke(
        &tools,
        &rig.inbox,
        rig.state.path(),
        InvokeParams {
            verb: "runs-remote".into(),
            argv: [
                "diff",
                "remote-fixture.invalid",
                "--cwd",
                "/srv/a'b",
                "--count",
                "2",
            ]
            .into_iter()
            .map(str::to_owned)
            .collect(),
            cwd: "/local".into(),
            dry_run: false,
            actor: ActorView {
                class: "human".into(),
                label: "operator".into(),
            },
            tty: false,
        },
        &mut |_, _| {},
    );
    assert_eq!(reply.exit_code, 0, "{reply:?}");
    let result = reply.result.unwrap();
    let steps = result["steps"].as_array().unwrap();
    assert_eq!(steps.len(), 3);
    assert_eq!(
        steps[0]["argv"],
        json!([
            "-o",
            "BatchMode=yes",
            "-o",
            "ConnectTimeout=10",
            "-o",
            "StrictHostKeyChecking=yes",
            "-a",
            "--",
            "remote-fixture.invalid",
            r#"cd '/srv/a'"'"'b' && GIT_OPTIONAL_LOCKS=0 git log --oneline --no-decorate -n 2"#
        ])
    );
    assert!(steps
        .iter()
        .all(|step| step["stdout"].as_str().unwrap().contains("REMOTE_OK")));
    assert!(rig.inbox.requests.lock().unwrap().is_empty());
    rig.no_records();
}

#[test]
fn a_post_command_starting_with_dash_is_kept_as_remote_shell_input() {
    let rig = Rig::new(MockSsh::default());
    let (reply, _) = rig.run(&[
        "deploy",
        "myhost",
        "--branch",
        "main",
        "--post",
        "-check-build",
    ]);
    assert_eq!(reply.exit_code, 0, "{reply:?}");
    let result = reply.result.unwrap();
    let argv = result["steps"][1]["argv"].as_array().unwrap();
    assert_eq!(argv.last().unwrap(), " -check-build");
    assert!(rig.ssh.commands().is_empty());
}
