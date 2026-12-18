use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::net::TcpListener;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use async_trait::async_trait;
use oxidepm_adapter_proto::messages::{ActorView, InvokeParams, InvokeResult, OutputStream};
use oxidepm_adapter_runs::record::{State, Store};
use oxidepm_adapter_runs::verbs::execute;
use oxidepm_adapter_runs_kit::approval::HostCall;
use oxidepm_adapter_runs_remote::{
    invoke_with_publish, run_curl, CurlOutput, PublishRunner, SshOutput, SshRunner,
};
use oxidepm_runtime_testkit::fixtures::FakeHost;
use serde_json::{json, Value};

const PUBLISH: &str = "publish.toml";
const LINT: &str = "lint.json";
const BUILD: &str = "build.json";
const TREE: &str = "current-tree";
const HOST: &str = "docs-fixture.invalid";
const REMOTE: &str = "/docs/site";
const ID: &str = "apr_0123456789abcdef0123456789abcdef";
const OTHER_ID: &str = "apr_00000000000000000000000000000000";

struct Rig {
    _root: tempfile::TempDir,
    cwd: PathBuf,
    state: PathBuf,
    calls: Mutex<Vec<Value>>,
    approval: Mutex<Value>,
    remote: FakeHost,
    response: Option<Response>,
}

impl Rig {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let cwd = root.path().join("project");
        let state = root.path().join("state/runs-remote");
        fs::create_dir_all(cwd.join("public")).unwrap();
        fs::create_dir_all(&state).unwrap();
        fs::write(cwd.join("public/index.html"), "new site").unwrap();
        let rig = Self {
            _root: root,
            cwd,
            state,
            calls: Mutex::default(),
            approval: Mutex::default(),
            remote: FakeHost::new(),
            response: None,
        };
        fs::create_dir_all(rig.remote.root.join("docs/site")).unwrap();
        fs::write(rig.remote.root.join("docs/site/index.html"), "old site").unwrap();
        rig.write_spec("http://127.0.0.1:1/", REMOTE);
        rig.summary(LINT, "PASS", TREE);
        rig.summary(BUILD, "PASS", TREE);
        rig
    }

    fn write_spec(&self, url: &str, remote: &str) {
        fs::write(
            self.cwd.join(PUBLISH),
            format!(
                r#"name = "website"
host = "{HOST}"
site_dir = "public"
remote_dir = "{remote}"
remote_base = "/docs"
tree = "{TREE}"
live_wait_secs = 0

[gates]
lint_summary = "{LINT}"
build_summary = "{BUILD}"

[[live]]
url = "{url}"
expect = "new site"
"#
            ),
        )
        .unwrap();
    }

    fn summary(&self, file: &str, verdict: &str, tree: &str) {
        let summary = json!({
            "schema": "runs-summary",
            "version": 1,
            "run_id": "site-check",
            "campaign": "site-check",
            "source_id": null,
            "tree_hash": tree,
            "verdict": verdict,
            "rows": [{
                "id": "check",
                "verdict": "PASS",
                "code": null,
                "text": "check passed",
                "log": "runs/logs/site-check.log",
                "log_sha256": "0".repeat(64),
                "ended_ms": 1
            }],
            "areas_declared": [],
            "areas_covered": [],
            "finished_ms": 2
        });
        fs::write(self.cwd.join(file), serde_json::to_vec(&summary).unwrap()).unwrap();
    }

    fn edit_spec(&self, edit: impl FnOnce(String) -> String) {
        let path = self.cwd.join(PUBLISH);
        fs::write(&path, edit(fs::read_to_string(&path).unwrap())).unwrap();
    }

    fn run(&self, flags: &[&str]) -> (InvokeResult, Vec<String>) {
        self.run_as(flags, "human", false)
    }

    fn run_as(&self, flags: &[&str], actor: &str, dry_run: bool) -> (InvokeResult, Vec<String>) {
        let mut printed = Vec::new();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let _runtime = runtime.enter();
        let reply = invoke_with_publish(
            self,
            self,
            self,
            &self.state,
            InvokeParams {
                verb: "runs-remote".into(),
                argv: ["docs-publish", PUBLISH]
                    .into_iter()
                    .chain(flags.iter().copied())
                    .map(str::to_owned)
                    .collect(),
                cwd: self.cwd.to_str().unwrap().into(),
                actor: ActorView {
                    label: "operator".into(),
                    class: actor.into(),
                },
                dry_run,
                tty: false,
            },
            &mut |_: OutputStream, line| printed.push(line.to_owned()),
        );
        (reply, printed)
    }

    fn assert_no_writes(&self) {
        assert!(self.calls.lock().unwrap().is_empty());
        assert!(!self.state.join("runs/records.jsonl").exists());
        self.assert_host_untouched();
    }

    fn assert_host_untouched(&self) {
        assert!(self.remote.ssh_calls().is_empty());
        assert!(self.remote.rsync_calls().is_empty());
        assert_eq!(self.remote_file("site"), "old site");
        assert!(!self.remote.root.join("docs/site.next").exists());
    }

    fn remote_file(&self, folder: &str) -> String {
        fs::read_to_string(
            self.remote
                .root
                .join("docs")
                .join(folder)
                .join("index.html"),
        )
        .unwrap()
    }

    fn with_web(status: u16, body: Vec<u8>) -> (Self, Web) {
        let mut rig = Self::new();
        let response = Response {
            status,
            body: body.into(),
        };
        let web = Web::new(response.clone());
        rig.response = Some(response);
        rig.write_spec(&web.url, REMOTE);
        (rig, web)
    }

    fn approve(&self) {
        let reply = self.run(&["--request"]).0;
        assert_eq!(reply.exit_code, 0, "{reply:?}");
        self.approval.lock().unwrap()["state"] = json!("approved");
    }

    fn refused(&self, message: &str) {
        let (reply, _) = self.run(&["--request"]);
        assert_eq!(reply.exit_code, 1, "{reply:?}");
        assert!(reply.result.unwrap()["error"]
            .as_str()
            .unwrap()
            .contains(message));
        self.assert_no_writes();
    }
}

impl HostCall for Rig {
    fn request(&self, request: Value) -> io::Result<Value> {
        self.calls.lock().unwrap().push(request.clone());
        let mut entry = self.approval.lock().unwrap();
        match request["type"].as_str().unwrap() {
            "approval.request" => {
                *entry = json!({
                    "id": ID,
                    "requester": "adapter:runs-remote",
                    "kind": request["kind"],
                    "subject": request["subject"],
                    "subject_sha256": request["subject_sha256"],
                    "state": "pending",
                });
            }
            "approval.consume" => {
                if request["id"] != entry["id"] || entry["state"] != "approved" {
                    return Ok(json!({"type": "error", "code": "E_APPROVAL_CONFLICT"}));
                }
                for key in ["kind", "subject", "subject_sha256"] {
                    if request[key] != entry[key] {
                        return Ok(json!({"type": "error", "code": "E_APPROVAL_CONFLICT"}));
                    }
                }
                entry["state"] = json!("consumed");
                entry["decider"] = json!("human:operator");
            }
            _ => panic!("unexpected approval call"),
        }
        Ok(json!({"type": "approval", "approval": *entry}))
    }
}

#[test]
fn the_default_and_dry_run_print_the_same_offline_plan() {
    let rig = Rig::new();
    let (reply, printed) = rig.run(&[]);
    let (dry, _) = rig.run_as(&[], "human", true);
    assert_eq!(reply.exit_code, 0, "{reply:?}");
    let plan = reply.result.unwrap();
    assert_eq!(dry.result.unwrap(), plan);
    assert_eq!(plan["host"], HOST);
    assert_eq!(plan["remote_dir"], REMOTE);
    assert_eq!(plan["site"]["files"], 1);
    assert_eq!(plan["site"]["digest"].as_str().unwrap().len(), 64);
    assert_eq!(plan["plan_digest"].as_str().unwrap().len(), 64);
    assert!(printed.iter().any(|line| line.contains("rsync")));
    assert!(printed.iter().any(|line| line.contains("ssh")));
    assert!(printed.iter().any(|line| line.contains("curl")));
    assert!(printed
        .iter()
        .any(|line| line.contains("swapped back once")));
    rig.assert_no_writes();
}

#[test]
fn requesting_approval_binds_the_plan_without_contacting_the_host() {
    let rig = Rig::new();
    let preview = rig.run(&[]).0.result.unwrap();
    let (reply, printed) = rig.run(&["--request"]);
    assert_eq!(reply.exit_code, 0, "{reply:?}");
    let pending = reply.result.unwrap();
    assert_eq!(pending["approval_id"], ID);
    assert!(printed.iter().any(|line| line.contains(ID)));
    assert!(!rig.state.join("runs").exists());
    let calls = rig.calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0]["kind"], "runs.docs-publish");
    assert_eq!(calls[0]["subject_sha256"], preview["plan_digest"]);
}

#[test]
fn approval_flags_are_refused_for_dry_run_and_non_human_calls() {
    let rig = Rig::new();
    for flags in [&["--request"][..], &["--approval", ID][..]] {
        for (actor, dry_run, error) in [
            ("ai", false, "only a person"),
            ("human", true, "live invocation"),
        ] {
            let (reply, _) = rig.run_as(flags, actor, dry_run);
            assert_ne!(reply.exit_code, 0, "{reply:?}");
            assert!(reply.result.unwrap()["error"]
                .as_str()
                .unwrap()
                .contains(error));
        }
    }
    rig.assert_no_writes();
}

#[async_trait]
impl SshRunner for Rig {
    async fn run(&self, argv: &[String]) -> io::Result<SshOutput> {
        let [options @ .., separator, host, script] = argv else {
            panic!("invalid ssh arguments: {argv:?}");
        };
        assert_eq!(separator, "--");
        assert_eq!(host, HOST);
        let script = script.replace("'/docs", &format!("'{}/docs", self.remote.root.display()));
        let mut cmd = Command::new(self.remote.bin_dir.join("ssh"));
        self.remote.configure_command(&mut cmd);
        command_output(cmd.args(options).args([separator, host, &script]))
    }
}

#[test]
fn a_failed_lint_summary_blocks_approval() {
    let rig = Rig::new();
    rig.summary(LINT, "FAIL", TREE);
    rig.refused("lint_summary");
}

#[test]
fn a_failed_build_summary_blocks_approval() {
    let rig = Rig::new();
    rig.summary(BUILD, "FAIL", TREE);
    rig.refused("build_summary");
}

#[test]
fn a_partial_pass_blocks_approval() {
    let rig = Rig::new();
    rig.summary(BUILD, "PARTIAL PASS", TREE);
    rig.refused("PARTIAL PASS");
}

#[test]
fn different_summary_trees_block_approval() {
    let rig = Rig::new();
    rig.summary(BUILD, "PASS", "other-tree");
    rig.refused("build_summary");
}

#[test]
fn a_missing_tree_or_mismatched_tree_label_blocks_approval() {
    let rig = Rig::new();
    rig.summary(LINT, "PASS", "");
    rig.refused("lint_summary");
    rig.summary(LINT, "PASS", TREE);
    rig.edit_spec(|spec| spec.replace(TREE, "other-tree"));
    rig.refused("tree");
}

#[test]
fn an_invalid_summary_schema_blocks_approval() {
    let rig = Rig::new();
    let path = rig.cwd.join(LINT);
    let mut summary: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    summary["version"] = json!(2);
    fs::write(path, serde_json::to_vec(&summary).unwrap()).unwrap();
    rig.refused("lint_summary");
}

#[test]
fn symlinks_in_the_site_block_approval() {
    let rig = Rig::new();
    symlink("index.html", rig.cwd.join("public/link.html")).unwrap();
    rig.refused("site_dir");
    fs::remove_file(rig.cwd.join("public/link.html")).unwrap();
    symlink("public", rig.cwd.join("site-link")).unwrap();
    rig.edit_spec(|spec| spec.replace("\"public\"", "\"site-link\""));
    rig.refused("site_dir");
}

#[test]
fn a_site_outside_the_working_directory_is_refused() {
    let rig = Rig::new();
    let outside = rig._root.path().join("elsewhere");
    fs::create_dir(&outside).unwrap();
    rig.edit_spec(|spec| spec.replace("public", outside.to_str().unwrap()));
    rig.refused("site_dir");
}

#[test]
fn an_oversized_site_is_refused() {
    let rig = Rig::new();
    let file = fs::File::create(rig.cwd.join("public/big")).unwrap();
    file.set_len(1024 * 1024 * 1024 + 1).unwrap();
    rig.refused("site_dir");
}

#[test]
fn a_remote_directory_must_be_strictly_inside_its_base() {
    let rig = Rig::new();
    for remote in ["/docsite/site", "/docs", "/docs/../elsewhere"] {
        rig.write_spec("http://127.0.0.1:1/", remote);
        rig.refused("remote_dir");
    }
}

#[test]
fn live_checks_require_http_urls_without_credentials() {
    let rig = Rig::new();
    for url in [
        "https://user:password@docs.invalid/",
        "https://@docs.invalid/",
        "file:///etc/hostname",
    ] {
        rig.write_spec(url, REMOTE);
        rig.refused("live");
    }
}

#[test]
fn campaign_summaries_carry_the_configured_tree() {
    let rig = Rig::new();
    fs::write(
        rig.cwd.join("lint.toml"),
        format!(
            r#"name = "lint"
tree = "{TREE}"
[[rows]]
id = "lint"
argv = ["sh", "-c", "printf 'LINT OK\\n'"]
timeout_secs = 5
pass_line = "^LINT OK$"
"#
        ),
    )
    .unwrap();
    let state = rig.state.with_file_name("runs");
    fs::create_dir_all(&state).unwrap();
    let run = execute(
        &state,
        &InvokeParams {
            verb: "runs-campaign".into(),
            argv: vec!["start".into(), "lint.toml".into()],
            cwd: rig.cwd.to_str().unwrap().into(),
            actor: ActorView {
                class: "human".into(),
                label: "operator".into(),
            },
            dry_run: false,
            tty: false,
        },
    )
    .unwrap();
    assert_eq!(run.data["verdict"], "PASS", "{}", run.text);
    let path = Path::new(run.data["summary"].as_str().unwrap());
    let summary: Value = serde_json::from_slice(&fs::read(state.join(path)).unwrap()).unwrap();
    assert_eq!(summary["tree_hash"], TREE);
}

#[async_trait]
impl PublishRunner for Rig {
    async fn rsync(&self, argv: &[String]) -> io::Result<SshOutput> {
        assert_eq!(argv.last().unwrap(), &format!("{HOST}:{REMOTE}.next/"));
        let mut cmd = Command::new(self.remote.bin_dir.join("rsync"));
        self.remote.configure_command(&mut cmd);
        command_output(cmd.args(argv))
    }

    async fn curl(&self, argv: &[String]) -> io::Result<CurlOutput> {
        let response = self.response.as_ref().expect("unexpected live check");
        let curl = Path::new("/usr/bin/curl");
        if curl.is_file() {
            return run_curl(curl, argv).await;
        }
        const LIMIT: usize = 1024 * 1024;
        let bytes = &response.body;
        let prefix = argv.iter().any(|arg| arg == "--ignore-content-length");
        let (code, body) = if bytes.len() > LIMIT {
            (63, if prefix { &bytes[..LIMIT] } else { &[] })
        } else {
            (i32::from(response.status >= 400) * 22, &bytes[..])
        };
        let mut stdout = body.to_vec();
        stdout.extend_from_slice(format!("{:03}", response.status).as_bytes());
        Ok(CurlOutput {
            exit_code: Some(code),
            stdout,
        })
    }
}

fn command_output(command: &mut Command) -> io::Result<SshOutput> {
    let output = command.output()?;
    Ok(SshOutput {
        exit_code: output.status.code(),
        stdout: String::from_utf8(output.stdout).unwrap(),
        stderr: String::from_utf8(output.stderr).unwrap(),
    })
}

#[derive(Clone)]
struct Response {
    status: u16,
    body: Arc<[u8]>,
}

struct Web {
    url: String,
    stop: Arc<AtomicBool>,
    calls: Arc<AtomicUsize>,
    worker: Option<JoinHandle<()>>,
}

impl Web {
    fn new(response: Response) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let calls = Arc::new(AtomicUsize::new(0));
        let stopping = Arc::clone(&stop);
        let observed = Arc::clone(&calls);
        let thread = thread::spawn(move || {
            while !stopping.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        observed.fetch_add(1, Ordering::Relaxed);
                        stream
                            .set_read_timeout(Some(Duration::from_secs(2)))
                            .unwrap();
                        stream
                            .set_write_timeout(Some(Duration::from_secs(2)))
                            .unwrap();
                        for line in BufReader::new(&stream).lines() {
                            if line.unwrap().is_empty() {
                                break;
                            }
                        }
                        write!(
                            stream,
                            "HTTP/1.1 {} Fixture\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            response.status,
                            response.body.len(),
                        )
                        .unwrap();
                        // curl may close after the declared size or after consuming its prefix.
                        let _ = stream.write_all(&response.body);
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => panic!("accept loopback connection: {error}"),
                }
            }
        });
        Self {
            url,
            stop,
            calls,
            worker: Some(thread),
        }
    }

    fn assert_contacted(&self) {
        if Path::new("/usr/bin/curl").is_file() {
            assert!(self.calls.load(Ordering::Relaxed) > 0);
        }
    }
}

impl Drop for Web {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.worker.take().unwrap().join().unwrap();
    }
}

#[test]
fn unknown_and_consumed_approvals_leave_the_host_untouched() {
    let rig = Rig::new();
    rig.approve();
    for id in [OTHER_ID, ID] {
        if id == ID {
            rig.approval.lock().unwrap()["state"] = json!("consumed");
        }
        let reply = rig.run(&["--approval", id]).0;
        assert_ne!(reply.exit_code, 0, "{reply:?}");
        assert!(reply.result.unwrap()["error"]
            .as_str()
            .unwrap()
            .contains("E_APPROVAL_CONFLICT"));
        rig.assert_host_untouched();
        assert!(!rig.state.join("runs").exists());
    }
}

#[test]
fn editing_a_same_size_site_file_invalidates_the_approval() {
    let rig = Rig::new();
    rig.approve();
    fs::write(rig.cwd.join("public/index.html"), "bad site").unwrap();
    let reply = rig.run(&["--approval", ID]).0;
    assert_ne!(reply.exit_code, 0, "{reply:?}");
    assert!(reply.result.unwrap()["error"]
        .as_str()
        .unwrap()
        .contains("E_APPROVAL_CONFLICT"));
    rig.assert_host_untouched();
}

#[test]
fn approved_publish_swaps_the_folder_keeps_the_previous_and_records_pass() {
    let (rig, web) = Rig::with_web(200, b"welcome to the new site".to_vec());
    let previous = rig.remote.root.join("docs/site.prev");
    fs::create_dir(&previous).unwrap();
    fs::write(previous.join("old"), "older").unwrap();
    rig.approve();
    rig.assert_host_untouched();
    let reply = rig.run(&["--approval", ID]).0;
    assert_eq!(reply.exit_code, 0, "{reply:?}");
    assert_eq!(rig.remote_file("site"), "new site");
    assert_eq!(rig.remote_file("site.prev"), "old site");
    assert!(!previous.join("old").exists());
    assert_eq!(rig.remote.rsync_calls().len(), 1);
    assert_eq!(rig.remote.ssh_calls().len(), 4);
    let records = Store::open(&rig.state).unwrap().runs(None).unwrap();
    assert_eq!(records[0].state, State::Passed);
    assert_eq!(records[0].run.tree_hash.as_deref(), Some(TREE));
    assert_eq!(records[0].detail["approval_id"], ID);
    web.assert_contacted();
}

#[test]
fn a_bad_status_swaps_back_once_and_records_a_failed_run() {
    let (rig, web) = Rig::with_web(503, b"new site".to_vec());
    rig.approve();
    let reply = rig.run(&["--approval", ID]).0;
    assert_eq!(reply.exit_code, 1, "{reply:?}");
    let data = reply.result.unwrap();
    assert_eq!(data["verdict"], "FAIL");
    assert_eq!(data["rolled_back"], true);
    assert_eq!(rig.remote_file("site"), "old site");
    assert_eq!(rig.remote_file("site.bad"), "new site");
    assert_eq!(rig.remote.ssh_calls().len(), 6);
    let records = Store::open(&rig.state).unwrap().runs(None).unwrap();
    assert_eq!(records[0].state, State::RolledBack);
    assert_eq!(records[0].detail["rolled_back_from"], "failed");
    web.assert_contacted();
}

#[test]
fn live_check_matches_only_within_the_first_mebibyte() {
    const LIMIT: usize = 1024 * 1024;
    let marker = b"new site";
    for offset in [LIMIT - marker.len(), LIMIT - marker.len() + 1] {
        let mut body = vec![b'x'; offset];
        body.extend_from_slice(marker);
        body.extend_from_slice(b"outside the limit");
        let (rig, web) = Rig::with_web(200, body);
        rig.approve();
        let reply = rig.run(&["--approval", ID]).0;
        assert_eq!(
            reply.exit_code,
            i32::from(offset + marker.len() > LIMIT),
            "{reply:?}"
        );
        web.assert_contacted();
    }
}

#[test]
fn a_linked_remote_parent_refuses_to_transfer() {
    let (rig, _) = Rig::with_web(200, b"new site".to_vec());
    let docs = rig.remote.root.join("docs");
    let outside = rig._root.path().join("outside");
    fs::rename(&docs, &outside).unwrap();
    symlink(&outside, docs).unwrap();
    rig.approve();
    let reply = rig.run(&["--approval", ID]).0;
    assert_eq!(reply.exit_code, 1, "{reply:?}");
    assert!(reply.result.unwrap()["run"].is_object());
    assert_eq!(rig.remote.ssh_calls().len(), 1);
    assert!(rig.remote.rsync_calls().is_empty());
    assert_eq!(
        fs::read_to_string(outside.join("site/index.html")).unwrap(),
        "old site"
    );
}

#[test]
fn rejects_root_remote_base_and_shallow_remote_dir() {
    for (remote_base, remote_dir) in [("/", "/site"), ("/", "/docs/site")] {
        let rig = Rig::new();
        rig.edit_spec(|text| {
            text.replace(
                "remote_base = \"/docs\"",
                &format!("remote_base = \"{remote_base}\""),
            )
            .replace(
                "remote_dir = \"/docs/site\"",
                &format!("remote_dir = \"{remote_dir}\""),
            )
        });
        let (reply, _) = rig.run(&[]);
        assert_eq!(reply.exit_code, 1, "{remote_base} {remote_dir}: {reply:?}");
        assert!(reply.result.unwrap()["error"]
            .as_str()
            .unwrap()
            .contains("at least two levels below /"));
    }
}

#[test]
fn allows_summary_paths_under_symlinked_state_ancestor() {
    let mut rig = Rig::new();
    let real_state = rig._root.path().join("real-state");
    let linked_state = rig._root.path().join("linked-state");
    let runs_summaries = real_state.join("runs/runs/summaries");
    fs::create_dir_all(real_state.join("runs-remote")).unwrap();
    fs::create_dir_all(&runs_summaries).unwrap();
    symlink(&real_state, &linked_state).unwrap();
    rig.state = linked_state.join("runs-remote");

    fs::copy(rig.cwd.join(LINT), runs_summaries.join(LINT)).unwrap();
    fs::copy(rig.cwd.join(BUILD), runs_summaries.join(BUILD)).unwrap();
    fs::remove_file(rig.cwd.join(LINT)).unwrap();
    fs::remove_file(rig.cwd.join(BUILD)).unwrap();
    rig.edit_spec(|text| {
        text.replace(
            &format!("lint_summary = \"{LINT}\""),
            &format!("lint_summary = \"runs/summaries/{LINT}\""),
        )
        .replace(
            &format!("build_summary = \"{BUILD}\""),
            &format!(
                "build_summary = \"{}\"",
                linked_state
                    .join("runs/runs/summaries")
                    .join(BUILD)
                    .display()
            ),
        )
    });
    let (reply, _) = rig.run(&[]);
    assert_eq!(reply.exit_code, 0, "{reply:?}");

    // A symbolic link inside the summaries directory itself is still rejected,
    // both when pointing to another file inside the directory and when escaping it.
    fs::remove_file(runs_summaries.join(LINT)).unwrap();
    symlink(runs_summaries.join(BUILD), runs_summaries.join(LINT)).unwrap();
    let (reply, _) = rig.run(&[]);
    assert_eq!(reply.exit_code, 1, "{reply:?}");
    let err = reply.result.unwrap()["error"].as_str().unwrap().to_owned();
    assert!(err.contains("symbolic links are not allowed"), "{err}");

    fs::remove_file(runs_summaries.join(LINT)).unwrap();
    let outside = rig._root.path().join("outside-lint.json");
    fs::copy(runs_summaries.join(BUILD), &outside).unwrap();
    symlink(&outside, runs_summaries.join(LINT)).unwrap();
    let (reply, _) = rig.run(&[]);
    assert_eq!(reply.exit_code, 1, "{reply:?}");
    let err = reply.result.unwrap()["error"].as_str().unwrap().to_owned();
    assert!(
        err.contains("outside the base directory")
            || err.contains("symbolic links are not allowed"),
        "{err}"
    );
}
