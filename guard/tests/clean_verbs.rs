use std::fs::{self, File};
use std::io::{BufRead, BufReader, Write};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use oxidepm_adapter_guard::ledger::plan::Plan;
use oxidepm_adapter_proto::Limits;
use oxidepm_core::approval::valid_id;
use oxidepm_runtime_testkit::{core_bins, wait_for, Adapter, Env, Run};
use serde_json::{json, Value};

struct Daemon(Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        if !matches!(self.0.try_wait(), Ok(Some(_))) {
            // SAFETY: This child belongs to the fixture and has not been reaped.
            unsafe { libc::kill(self.0.id() as i32, libc::SIGTERM) };
            if !wait_for(15, || matches!(self.0.try_wait(), Ok(Some(_)))) {
                let _ = self.0.kill();
            }
            let _ = self.0.wait();
        }
    }
}

struct Fixture {
    _daemon: Daemon,
    env: Env,
    state: PathBuf,
    parent: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        Self::with_write_grant(true)
    }

    fn with_write_grant(write: bool) -> Self {
        let mut env = Env::bare(&[]);
        let socket = env.home.join("daemon.sock");
        fs::write(
            env.home.join("daemon.toml"),
            "approval_allow_noninteractive = true\n",
        )
        .unwrap();
        // SAFETY: This is the daemon owned by the fixture.
        assert_eq!(
            unsafe { libc::kill(env.daemon_pid() as i32, libc::SIGTERM) },
            0
        );
        let lock = oxidepm_core::Paths::new(&env.home).lock();
        assert!(wait_for(15, || !socket.exists()
            && File::open(&lock).unwrap().try_lock().is_ok()));
        let stderr = env.home.join("fixture-daemon.stderr");
        let daemon = Daemon(
            Command::new(&core_bins().daemon)
                .env("HOME", &env.home)
                .env("OXIDEPM_HOME", &env.home)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(File::create(&stderr).unwrap())
                .spawn()
                .unwrap(),
        );
        assert!(
            wait_for(30, || UnixStream::connect(&socket).is_ok()),
            "{}",
            fs::read_to_string(stderr).unwrap()
        );

        let parent = env.project().join("build/lanes");
        fs::create_dir_all(&parent).unwrap();
        let state = env.adapter_state_dir("guard");
        fs::write(
            state.join("config.toml"),
            format!(
                "protected_names = ['evidence']\n[ledger]\ntick_seconds = 1\n\
                 [ledger.clean]\nallowed_parents = [{}]\nmin_age_days = 0\n\
                 [ledger.lanes.first]\nroots = [{}]\n\
                 [ledger.lanes.second]\nroots = [{}]\n\
                 [ledger.lanes.keep]\nroots = [{}]\n",
                json!(parent),
                json!(parent.join("first")),
                json!(parent.join("second")),
                json!(parent.join("keep")),
            ),
        )
        .unwrap();
        for lane in ["first", "second", "keep"] {
            let path = parent.join(lane);
            fs::create_dir(&path).unwrap();
            fs::write(path.join("output"), vec![0u8; 8192]).unwrap();
        }
        let mut package = Adapter::new(
            env!("CARGO_MANIFEST_DIR"),
            env!("CARGO_BIN_EXE_oxidepm-guard"),
        );
        let mut manifest: Value = serde_json::from_str(&package.manifest).unwrap();
        if write {
            manifest["permissions"]["fs"]["write"] = json!(["$STATE", parent]);
        } else {
            manifest["permissions"]["fs"]["read"]
                .as_array_mut()
                .unwrap()
                .push(json!(parent));
        }
        package.manifest = manifest.to_string();
        env.install(&package);
        let states = env.cli(&[
            "guard",
            "ledger",
            "lane-state",
            "first=merged",
            "second=merged",
            "keep=active",
        ]);
        assert_eq!(states.code, 0, "{}", states.all());
        assert!(
            wait_for(20, || {
                let run = env.cli(&["--json", "guard", "ledger"]);
                run.code == 0
                    && ["first", "second", "keep"].iter().all(|lane| {
                        let body: Value = serde_json::from_str(&run.stdout).unwrap();
                        body["result"]["lanes"][lane]["figure"]["reach"] == "ok"
                    })
            }),
            "{}",
            env.daemon_stderr()
        );
        Self {
            _daemon: daemon,
            env,
            state,
            parent,
        }
    }

    fn run(&self, args: &[&str]) -> Run {
        self.env
            .cli(&[&["guard", "ledger", "clean"][..], args].concat())
    }

    fn result(&self, args: &[&str]) -> Value {
        let run = self
            .env
            .cli(&[&["--json", "guard", "ledger", "clean"][..], args].concat());
        assert_eq!(run.code, 0, "{}", run.all());
        serde_json::from_str::<Value>(&run.stdout).unwrap()["result"].clone()
    }

    fn plan(&self) -> (String, String) {
        let result = self.result(&["--plan", "--json"]);
        let id = result["plan_id"].as_str().unwrap().to_owned();
        let digest = result["digest"].as_str().unwrap().to_owned();
        let plan = Plan::load(&self.state, &id).unwrap();
        assert_eq!(plan.digest(), digest);
        assert_eq!(plan.items.len(), 2);
        for (shown, item) in result["items"].as_array().unwrap().iter().zip(&plan.items) {
            assert_eq!(shown["path"], json!(item.path()));
        }
        (id, digest)
    }

    fn request(&self, plan: &str) -> String {
        let run = self.run(&["--request", plan]);
        assert_eq!(run.code, 0, "{}", run.all());
        let id = run
            .stdout
            .lines()
            .next()
            .unwrap()
            .strip_prefix("approval=")
            .unwrap();
        assert!(valid_id(id));
        assert!(run
            .stdout
            .contains(&format!("oxidepm approvals approve {id}")));
        for lane in ["first", "second"] {
            assert!(run
                .stdout
                .contains(self.parent.join(lane).to_str().unwrap()));
        }
        id.to_owned()
    }

    fn apply(&self, plan: &str, approval: &str) -> Run {
        self.assert_plan_in_fixture(plan);
        self.run(&["--apply", plan, "--approval", approval])
    }

    fn assert_plan_in_fixture(&self, plan: &str) {
        let plan = Plan::load(&self.state, plan).unwrap();
        let root = fs::canonicalize(self.env.dir.path()).unwrap();
        assert!(!plan.items.is_empty());
        for item in plan.items {
            let path = item.path();
            assert_eq!(path.parent().unwrap(), self.parent);
            assert!(self.parent.starts_with(&root));
            if path.exists() {
                assert!(fs::canonicalize(&path).unwrap().starts_with(&root));
            }
        }
    }

    fn job(&self, applied: Run) -> Value {
        assert_eq!(applied.code, 0, "{}", applied.all());
        let id = applied
            .stdout
            .trim()
            .strip_prefix("job=")
            .unwrap()
            .strip_suffix(" started")
            .unwrap();
        let mut status = Value::Null;
        assert!(
            wait_for(20, || {
                status = self.result(&["--status", id]);
                status["state"] != "running"
            }),
            "{status}"
        );
        assert_eq!(status["job_id"], id);
        assert_eq!(status, self.result(&["--status"]));
        status
    }

    fn approval(&self, id: &str) -> Value {
        self.env.rpc(json!({"type":"approval.show","id":id}))["approval"].clone()
    }

    fn approve(&self, id: &str) {
        let reply = self
            .env
            .rpc(json!({"type":"approval.decide","id":id,"decision":"approve"}));
        assert_eq!(reply["type"], "approval", "{reply}");
        assert_eq!(reply["approval"]["state"], "approved", "{reply}");
    }

    fn replace_plan(&self, plan: &str, edit: impl FnOnce(&mut Value)) {
        let path = self.state.join("plans").join(format!("{plan}.json"));
        let mut value = read_json(&path);
        edit(&mut value);
        fs::write(path, value.to_string()).unwrap();
    }

    fn files_remain(&self) {
        for lane in ["first", "second", "keep"] {
            assert_eq!(
                fs::read(self.parent.join(lane).join("output")).unwrap(),
                vec![0u8; 8192]
            );
        }
    }

    fn agent(&self, request: Value) -> Value {
        let mut socket = UnixStream::connect(self.env.home.join("agent.sock")).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        writeln!(socket, "{}", json!({
            "protocol":2, "request_id":"cleanup-agent", "actor":"human:operator", "request":request
        })).unwrap();
        let mut line = String::new();
        BufReader::new(socket).read_line(&mut line).unwrap();
        serde_json::from_str::<Value>(&line).unwrap()["response"].clone()
    }
}

fn read_json(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

fn refused(run: Run, code: &str) {
    assert_eq!(run.code, 2, "{}", run.all());
    assert!(run.stderr.contains(code), "{}", run.all());
}

#[test]
fn planning_and_preview_never_delete_or_post_an_approval() {
    let fixture = Fixture::new();
    let run = fixture.run(&[]);
    assert_eq!(run.code, 0, "{}", run.all());
    for lane in ["first", "second"] {
        assert!(run
            .stdout
            .contains(fixture.parent.join(lane).to_str().unwrap()));
    }
    assert!(run.stdout.contains("digest="));
    let (plan, _) = fixture.plan();
    let plans = fixture.state.join("plans");
    let saved = fs::read_dir(&plans).unwrap().count();
    let preview = fixture.env.cli(&["--dry-run", "guard", "ledger", "clean"]);
    assert_eq!(preview.code, 0, "{}", preview.all());
    assert_eq!(fs::read_dir(plans).unwrap().count(), saved);
    let grant = fixture.result(&["--grant"]);
    assert_eq!(grant["fs_write"], json!([fixture.parent]));
    let missing = fixture.run(&["--apply", &plan]);
    refused(missing, "cleanup stays a dry run");
    let preview = fixture
        .env
        .cli(&["--dry-run", "guard", "ledger", "clean", "--request", &plan]);
    assert_eq!(preview.code, 0, "{}", preview.all());
    fixture.files_remain();
    assert_eq!(
        fixture.env.rpc(json!({"type":"approval.list"}))["approvals"],
        json!([])
    );
    assert!(!fixture.state.join("clean-jobs.json").exists());
}

#[test]
fn a_person_approves_one_cleanup_of_exactly_the_planned_paths() {
    let fixture = Fixture::new();
    let (plan, digest) = fixture.plan();
    let approval = fixture.request(&plan);
    let row = fixture.approval(&approval);
    assert_eq!(row["requester"], "adapter:guard");
    assert_eq!(row["kind"], "guard.cleanup");
    assert_eq!(row["subject_sha256"], digest);
    assert!(row["subject"]
        .as_str()
        .unwrap()
        .starts_with(&format!("cleanup {plan}: 2 lanes, ")));
    assert!(row["purpose"].as_str().unwrap().contains("first"));
    let created: chrono::DateTime<chrono::Utc> =
        row["created_at"].as_str().unwrap().parse().unwrap();
    let expires: chrono::DateTime<chrono::Utc> =
        row["expires_at"].as_str().unwrap().parse().unwrap();
    assert_eq!((expires - created).num_seconds(), 600);
    refused(fixture.apply(&plan, &approval), "E_GUARD_APPROVAL_PENDING");
    fixture.files_remain();
    fixture.approve(&approval);
    fixture.assert_plan_in_fixture(&plan);
    let preview = fixture.env.cli(&[
        "--dry-run",
        "guard",
        "ledger",
        "clean",
        "--apply",
        &plan,
        "--approval",
        &approval,
    ]);
    assert_eq!(preview.code, 0, "{}", preview.all());
    assert_eq!(fixture.approval(&approval)["state"], "approved");
    fixture.files_remain();
    let job = fixture.job(fixture.apply(&plan, &approval));
    assert_eq!(job["state"], "completed", "{job}");
    assert_eq!(job["completed_items"], 2, "{job}");
    let items = job["report"]["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    let audit = fs::read_to_string(fixture.state.join("clean-audit.jsonl")).unwrap();
    assert_eq!(audit.lines().count(), 2);
    for (item, line) in items.iter().zip(audit.lines()) {
        assert_eq!(item["outcome"], "removed", "{item}");
        for key in ["free_before", "free_after", "freed_bytes", "expected_bytes"] {
            assert!(item[key].is_u64(), "{item}");
        }
        let line: Value = serde_json::from_str(line).unwrap();
        assert_eq!(line["plan_id"], plan);
        assert_eq!(line["path"], item["path"]);
        assert_eq!(line["outcome"], "removed");
    }
    assert!(!fixture.parent.join("first").exists());
    assert!(!fixture.parent.join("second").exists());
    assert!(fixture.parent.join("keep/output").exists());
    assert_eq!(fixture.approval(&approval)["state"], "consumed");
    let saved = read_json(&fixture.state.join("plans").join(format!("{plan}.json")));
    assert_eq!(saved["job_id"], job["job_id"]);
    refused(fixture.apply(&plan, &approval), "E_GUARD_CLEAN_PLAN_USED");
}

#[test]
fn a_changed_saved_plan_cannot_use_the_approval() {
    let fixture = Fixture::new();
    let (plan, _) = fixture.plan();
    let approval = fixture.request(&plan);
    fixture.approve(&approval);
    fixture.replace_plan(&plan, |stored| {
        stored["items"].as_array_mut().unwrap().reverse();
    });
    refused(fixture.apply(&plan, &approval), "E_GUARD_APPROVAL_CONFLICT");
    assert_eq!(fixture.approval(&approval)["state"], "approved");
    fixture.files_remain();
}

#[test]
fn a_new_protected_directory_refuses_the_whole_plan() {
    let fixture = Fixture::new();
    let (plan, _) = fixture.plan();
    let approval = fixture.request(&plan);
    fixture.approve(&approval);
    fs::create_dir(fixture.parent.join("second/evidence")).unwrap();
    fs::write(fixture.parent.join("second/evidence/keep"), b"keep").unwrap();
    let job = fixture.job(fixture.apply(&plan, &approval));
    assert!(
        job["report"]["refused"]
            .as_str()
            .unwrap()
            .contains("protected"),
        "{job}"
    );
    fixture.files_remain();
    assert!(fixture.parent.join("second/evidence/keep").exists());
}

#[test]
fn the_agent_socket_cannot_use_cleanup_or_approve_it() {
    let fixture = Fixture::new();
    let (plan, _) = fixture.plan();
    let approval = fixture.request(&plan);
    fixture.assert_plan_in_fixture(&plan);
    for args in [
        vec!["ledger", "clean"],
        vec!["ledger", "clean", "--request", &plan],
        vec!["ledger", "clean", "--apply", &plan, "--approval", &approval],
    ] {
        let reply = fixture.agent(json!({
            "type":"adapter", "op":"invoke", "verb":"guard", "argv":args, "cwd":fixture.env.project()
        }));
        assert_eq!(reply["code"], "E_POLICY_DENIED", "{reply}");
    }
    let reply = fixture.agent(json!({"type":"approval.decide","id":approval,"decision":"approve"}));
    assert_eq!(reply["code"], "E_POLICY_DENIED", "{reply}");
    refused(fixture.apply(&plan, &approval), "E_GUARD_APPROVAL_PENDING");
    fixture.files_remain();
    assert!(wait_for(5, || {
        fs::read_to_string(fixture.env.home.join("audit/audit.jsonl"))
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|record| {
                record["deny"]["code"] == "E_POLICY_DENIED" && record["actor"]["class"] == "ai"
            })
            .count()
            >= 4
    }));
}

#[test]
fn an_approval_addressed_to_guard_cannot_stand_in_for_its_request() {
    let fixture = Fixture::new();
    let (plan, digest) = fixture.plan();
    let original = fixture.request(&plan);
    let subject = fixture.approval(&original)["subject"].clone();
    let reply = fixture.agent(json!({
        "type":"approval.request", "kind":"guard.cleanup", "subject":subject, "subject_sha256":digest,
        "purpose":"Check the build output", "handler":"guard",
    }));
    assert_eq!(reply["type"], "approval", "{reply}");
    let addressed = reply["approval"]["id"].as_str().unwrap();
    fixture.approve(addressed);
    refused(fixture.apply(&plan, addressed), "E_GUARD_APPROVAL_CONFLICT");
    assert_eq!(fixture.approval(addressed)["state"], "approved");
    fixture.files_remain();
}

// Drive the service protocol directly to model an older host and delay an audit reply.
struct HostFixture {
    _child: Daemon,
    connection: BufReader<UnixStream>,
    root: PathBuf,
    stderr: PathBuf,
    output: String,
}

impl HostFixture {
    fn new(fixture: &Fixture, plans: &[&str]) -> Self {
        let root = fixture.env.dir.path().join("host-fixture");
        let state = root.join("adapters/state/guard");
        fs::create_dir_all(&state).unwrap();
        for id in plans {
            fixture.assert_plan_in_fixture(id);
            Plan::load(&fixture.state, id)
                .unwrap()
                .save(&state)
                .unwrap();
        }
        let (client, server) = UnixStream::pair().unwrap();
        server
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        server
            .set_write_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let stderr = root.join("guard.stderr");
        let child = Command::new(env!("CARGO_BIN_EXE_oxidepm-guard"))
            .current_dir(&root)
            .env("HOME", &state)
            .env("OXIDEPM_HOME", &root)
            .env("OXIDEPM_ADAPTER_PROTOCOLS", "1")
            .stdin(Stdio::from(OwnedFd::from(client.try_clone().unwrap())))
            .stdout(Stdio::from(OwnedFd::from(client)))
            .stderr(File::create(&stderr).unwrap())
            .spawn()
            .unwrap();
        let mut host = Self {
            _child: Daemon(child),
            connection: BufReader::new(server),
            root,
            stderr,
            output: String::new(),
        };
        host.send(json!({
            "jsonrpc":"2.0","method":"initialize","id":1,
            "params":{
                "protocols":[1], "host":{"name":"oxidepmd","version":"0.5.0"},
                "adapter":{"name":"guard","version":env!("CARGO_PKG_VERSION")},
                "kind":"service","grant":{"level":"read","scope":"opted-in"},
                "paths":{"state":state},"limits":Limits::PROTOCOL_1.for_initialize()
            }
        }));
        assert_eq!(host.finish(1)["name"], "guard");
        host
    }

    fn send(&mut self, frame: Value) {
        writeln!(self.connection.get_mut(), "{frame}").unwrap();
    }

    fn next(&mut self) -> Value {
        loop {
            let mut line = String::new();
            let read = self.connection.read_line(&mut line);
            assert!(
                matches!(read, Ok(n) if n > 0),
                "{read:?}: {}",
                fs::read_to_string(&self.stderr).unwrap()
            );
            let frame: Value = serde_json::from_str(&line).unwrap();
            match frame["params"]["request"]["type"].as_str() {
                Some("status") => {
                    self.reply(&frame, json!({"response":{"type":"status","apps":[]}}))
                }
                Some("clear_hold") => self.reply(
                    &frame,
                    json!({
                        "response":{"type":"error","code":"E_INVALID_SELECTOR"}
                    }),
                ),
                _ => return frame,
            }
        }
    }

    fn reply(&mut self, request: &Value, result: Value) {
        self.send(json!({"jsonrpc":"2.0","id":request["id"],"result":result}));
    }

    fn refuse(&mut self, request: &Value) {
        self.send(json!({"jsonrpc":"2.0","id":request["id"],"error":{
            "code":-32601,"message":"method not available"
        }}));
    }

    fn invoke(&mut self, id: u64, args: &[&str], class: &str) {
        self.output.clear();
        let argv = [&["ledger", "clean"][..], args].concat();
        self.send(json!({
            "jsonrpc":"2.0","method":"command.invoke","id":id,
            "params":{
                "verb":"guard","argv":argv,
                "cwd":self.root,"actor":{"class":class,"label":"fixture"}
            }
        }));
    }

    fn finish(&mut self, id: u64) -> Value {
        loop {
            let frame = self.next();
            if frame["method"] == "invoke.output" {
                assert_eq!(frame["params"]["id"], id, "{frame}");
                self.output
                    .push_str(frame["params"]["text"].as_str().unwrap());
            } else {
                assert_eq!(frame["id"], id, "{frame}");
                assert!(frame["method"].is_null(), "{frame}");
                assert!(frame["error"].is_null(), "{frame}");
                return frame["result"].clone();
            }
        }
    }
}

#[test]
fn cleanup_stays_a_dry_run_when_the_host_lacks_approvals() {
    let fixture = Fixture::new();
    let (plan, _) = fixture.plan();
    let mut host = HostFixture::new(&fixture, &[&plan]);
    for (id, action, request) in [
        (2, vec!["--request", &plan], "approval.request"),
        (
            3,
            vec![
                "--apply",
                &plan,
                "--approval",
                "apr_0123456789abcdef0123456789abcdef",
            ],
            "approval.show",
        ),
    ] {
        host.invoke(id, &action, "human");
        let frame = host.next();
        assert_eq!(frame["params"]["request"]["type"], request, "{frame}");
        host.refuse(&frame);
        let result = host.finish(id);
        assert_eq!(result["exit_code"], 2, "{result}");
        assert!(
            host.output.contains("cleanup stays a dry run"),
            "{}",
            host.output
        );
    }
    host.invoke(4, &["--request", &plan], "ai");
    let note = host.next();
    assert_eq!(note["method"], "host.audit_note", "{note}");
    assert!(note["params"]["text"].as_str().unwrap().contains("refused"));
    host.reply(&note, json!({}));
    assert_eq!(host.finish(4)["exit_code"], 2);
    assert!(host.output.contains("E_POLICY_DENIED"));
    fixture.files_remain();
}

#[test]
fn a_running_cleanup_replies_before_work_and_excludes_a_second_job() {
    let fixture = Fixture::new();
    let (plan, _) = fixture.plan();
    let (other, _) = fixture.plan();
    let approval_id = fixture.request(&plan);
    fixture.approve(&approval_id);
    let row = fixture.approval(&approval_id);
    let adapter = fixture
        .env
        .rpc(json!({"type":"adapter","op":"info","name":"guard"}));
    assert_eq!(adapter["type"], "adapter", "{adapter}");
    let mut host = HostFixture::new(&fixture, &[&plan, &other]);
    host.invoke(2, &["--apply", &plan, "--approval", &approval_id], "human");
    let show = host.next();
    assert_eq!(show["params"]["request"]["type"], "approval.show", "{show}");
    host.reply(
        &show,
        json!({"response":{"type":"approval","approval":row}}),
    );
    let info = host.next();
    assert_eq!(info["params"]["request"]["op"], "info", "{info}");
    host.reply(&info, json!({"response":adapter}));
    let consume = host.next();
    assert_eq!(
        consume["params"]["request"]["type"], "approval.consume",
        "{consume}"
    );
    let mut used = row;
    used["state"] = json!("consumed");
    host.reply(
        &consume,
        json!({"response":{"type":"approval","approval":used}}),
    );

    let started = host.finish(2);
    let job = started["result"]["job_id"].as_str().unwrap();
    assert_eq!(host.output, format!("job={job} started\n"));
    let note = host.next();
    assert_eq!(note["method"], "host.audit_note", "{note}");
    assert!(note["params"]["text"].as_str().unwrap().contains("started"));
    fixture.files_remain();

    host.invoke(3, &["--status", job], "human");
    let running = host.finish(3);
    assert_eq!(running["result"]["state"], "running", "{running}");
    assert_eq!(running["result"]["completed_items"], 0);
    host.invoke(4, &["--apply", &other, "--approval", &approval_id], "human");
    assert_eq!(host.finish(4)["exit_code"], 2);
    assert!(
        host.output.contains("E_GUARD_CLEAN_BUSY"),
        "{}",
        host.output
    );

    host.refuse(&note);
    assert!(wait_for(5, || {
        host.invoke(5, &["--status", job], "human");
        host.finish(5)["result"]["state"] == "failed"
    }));
    fixture.files_remain();
}

#[test]
fn a_read_grant_keeps_cleanup_in_dry_run_mode() {
    let fixture = Fixture::with_write_grant(false);
    let (plan, _) = fixture.plan();
    let approval = fixture.request(&plan);
    fixture.approve(&approval);
    refused(fixture.apply(&plan, &approval), "cleanup stays a dry run");
    assert_eq!(fixture.approval(&approval)["state"], "approved");
    assert!(!fixture.state.join("clean-jobs.json").exists());
    fixture.files_remain();
}
