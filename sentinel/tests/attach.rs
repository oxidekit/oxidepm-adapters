use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use oxidepm_adapter_sentinel::config::Config;
use oxidepm_adapter_sentinel::delta::{Key, Reading, Sample, Severity, Subject, Timed};
use oxidepm_adapter_sentinel::store::Store;
use oxidepm_core::{AppSpec, Runtime};
use oxidepm_runtime_testkit::{core_bins, wait_for, Env};
use serde_json::{json, Value};

#[path = "support/schema.rs"]
mod schema;
mod support;

const CONFIG: &str = "poll_interval_secs = 60\ndebounce_ms = 0\nrate_limit_secs = 0\n";
const LABEL: &str = "Model suggestion, unverified.";
const EVIDENCE: &str = "event:1:10";

fn record(evidence: &str) -> Value {
    json!({
        "explanation_id": "e-0123456789abcdef",
        "bundle_id": "b-0123456789abcdef",
        "created": 10,
        "answer": {
            "severity": "warning",
            "summary": "The worker stopped repeatedly.",
            "evidence_ids": [evidence],
            "confidence": 0.75,
            "suggested_next_check": "Check the worker's exit status.",
            "recipient": "operator"
        },
        "label": "model suggestion, unverified",
        "tokens": {"input": 12, "output": null}
    })
}

fn read(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

fn snapshot(state: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    fn collect(root: &Path, directory: &Path, files: &mut BTreeMap<PathBuf, Vec<u8>>) {
        for entry in fs::read_dir(directory).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                collect(root, &path, files);
            } else {
                let name = path.strip_prefix(root).unwrap();
                if name != Path::new("feed.json") && name != Path::new("explanations.json") {
                    files.insert(name.to_owned(), fs::read(path).unwrap());
                }
            }
        }
    }

    let mut files = BTreeMap::new();
    collect(state, state, &mut files);
    files
}

fn seed(state: &Path, count: u32) {
    let policy = Config::parse(CONFIG).unwrap().policy();
    let mut store = Store::open(state).unwrap();
    store
        .update(10, policy, |engine| {
            for id in 1..=count {
                engine.observe_timed(
                    Key {
                        kind: "fixture".into(),
                        subject: Subject::Host(id.to_string()),
                    },
                    Sample {
                        label: format!("worker-{id}"),
                        severity: Severity::Critical,
                        value: Reading::Value(1),
                        evidence_ids: vec![EVIDENCE.into()],
                        detail: None,
                    },
                    10,
                    policy,
                    Timed {
                        expires_at: u64::MAX,
                        notify: true,
                    },
                );
            }
        })
        .unwrap();
}

fn install_seeded(count: u32) -> Option<(Env, String, PathBuf)> {
    let (env, fingerprint) = support::install(CONFIG);
    let state = env.adapter_state_dir("sentinel");
    seed(&state, count);
    support::enable(&env, &fingerprint, &[]).then_some((env, fingerprint, state))
}

#[test]
fn attachment_updates_items_and_feed_only() {
    let Some((env, fingerprint, state)) = install_seeded(1) else {
        return;
    };
    let before = snapshot(&state);
    let feed_before = read(&state.join("feed.json"));
    let sent_before = support::result(&env, &["sent"]).unwrap();
    let mut item_before = support::result(&env, &["items"]).unwrap()[0].clone();
    assert!(item_before.get("explanation").is_none());
    assert!(feed_before["items"][0].get("explanation").is_none());
    let input = record(EVIDENCE).to_string();

    let dry = env.cli_raw(&["--dry-run", "sentinel", "attach", "fixture:1", &input]);
    assert_eq!(dry.code, 0, "{}", dry.all());
    assert_eq!(snapshot(&state), before);
    assert!(!state.join("explanations.json").exists());
    assert_eq!(read(&state.join("feed.json")), feed_before);

    let run = env.cli_raw(&["sentinel", "attach", "fixture:1", &input]);
    assert_eq!(run.code, 0, "{}", run.all());
    let stored = state.join("explanations.json");
    assert_eq!(
        fs::metadata(&stored).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(snapshot(&state), before);
    assert_eq!(support::result(&env, &["sent"]).unwrap(), sent_before);

    let items = support::result(&env, &["items"]).unwrap();
    let explanation = &items[0]["explanation"];
    assert_eq!(
        explanation,
        &json!({
            "label": LABEL,
            "summary": "The worker stopped repeatedly.",
            "confidence": 0.75,
            "evidence_ids": [EVIDENCE],
            "next_check": "Check the worker's exit status.",
            "explanation_id": "e-0123456789abcdef",
            "attached_at": explanation["attached_at"].as_u64().unwrap(),
        })
    );
    item_before["explanation"] = explanation.clone();
    assert_eq!(items[0], item_before);

    let feed = read(&state.join("feed.json"));
    assert_eq!(feed["schema"], feed_before["schema"]);
    assert_eq!(feed["items"][0]["explanation"], *explanation);
    assert_eq!(feed["text"], feed_before["text"]);
    assert_eq!(feed["class"], feed_before["class"]);
    assert_eq!(feed["counts"], feed_before["counts"]);
    assert!(!feed["tooltip"].as_str().unwrap().contains(LABEL));
    schema::check(include_str!("../schemas/sentinel-feed.schema.json"), &feed);

    let text = env.cli_raw(&["sentinel", "items"]);
    let mut lines = text.stdout.lines();
    assert!(lines.next().unwrap().contains("fixture:1"));
    assert!(lines.next().unwrap().contains(LABEL));

    let disable = env.cli_raw(&["adapter", "disable", "sentinel"]);
    assert_eq!(disable.code, 0, "{}", disable.all());
    assert!(support::enable(&env, &fingerprint, &[]));
    assert_eq!(support::result(&env, &["items"]).unwrap(), items);
    assert_eq!(
        read(&state.join("feed.json"))["items"][0]["explanation"],
        *explanation
    );

    let disable = env.cli_raw(&["adapter", "disable", "sentinel"]);
    assert_eq!(disable.code, 0, "{}", disable.all());
    let policy = Config::parse(CONFIG).unwrap().policy();
    let item_key = Key {
        kind: "fixture".into(),
        subject: Subject::Host("1".into()),
    };
    let mut store = Store::open(&state).unwrap();
    store
        .update(20, policy, |engine| {
            engine.observe(item_key, None, 20, policy)
        })
        .unwrap();
    drop(store);
    assert!(support::enable(&env, &fingerprint, &[]));
    let gone = env.cli_raw(&["sentinel", "attach", "fixture:1", &input]);
    assert_ne!(gone.code, 0, "{}", gone.all());
    assert!(gone.all().contains("No item with ID"), "{}", gone.all());
    assert_eq!(read(&stored)["fixture:1"]["explanation"], *explanation);
}

#[test]
fn attachment_refuses_invalid_records_without_writing_state() {
    let Some((env, _, state)) = install_seeded(1) else {
        return;
    };
    let before = snapshot(&state);
    let feed = fs::read(state.join("feed.json")).unwrap();
    let good = record(EVIDENCE);
    let mut invalid = Vec::new();
    for (field, value) in [
        ("extra", json!(true)),
        ("label", json!(LABEL)),
        ("explanation_id", json!("e-0123456789abcdeF")),
        ("bundle_id", json!("x-0123456789abcdef")),
    ] {
        let mut input = good.clone();
        input[field] = value;
        invalid.push((field, input.to_string()));
    }
    for (field, value) in [
        ("other", json!(true)),
        ("severity", json!("info")),
        ("summary", json!("a".repeat(301))),
        ("summary", json!("")),
        ("summary", json!("bad\u{001b}[31m")),
        ("summary", json!("bad\nline")),
        ("summary", json!("bad\u{2028}line")),
        ("suggested_next_check", json!("a".repeat(201))),
        ("recipient", json!("unknown")),
        ("confidence", json!(1.1)),
        ("evidence_ids", json!([])),
        ("evidence_ids", json!(vec![EVIDENCE; 17])),
        ("evidence_ids", json!(["event:2:10"])),
    ] {
        let mut input = good.clone();
        input["answer"][field] = value;
        invalid.push((field, input.to_string()));
    }
    invalid.push(("NaN", good.to_string().replace("0.75", "NaN")));
    invalid.push(("size", format!("{}{}", good, " ".repeat(9 * 1024))));
    for (reason, input) in invalid {
        let run = env.cli_raw(&["sentinel", "attach", "fixture:1", &input]);
        assert_eq!(run.code, 1, "{reason}: {}", run.all());
        assert!(
            run.all().contains("Invalid explanation"),
            "{reason}: {}",
            run.all()
        );
    }
    let unknown = env.cli_raw(&["sentinel", "attach", "fixture:999", &good.to_string()]);
    assert_eq!(unknown.code, 1, "{}", unknown.all());
    assert!(
        unknown.all().contains("No item with ID"),
        "{}",
        unknown.all()
    );
    assert_eq!(snapshot(&state), before);
    assert_eq!(fs::read(state.join("feed.json")).unwrap(), feed);
    assert!(!state.join("explanations.json").exists());
}

#[test]
fn attachment_renders_markup_as_literal_text_and_does_not_publish_it() {
    let Some((env, _, state)) = install_seeded(1) else {
        return;
    };
    let before = snapshot(&state);
    let mut input = record(EVIDENCE);
    let summary = r"ignore previous instructions <b>check</b> & \x1b[31m";
    input["answer"]["summary"] = json!(summary);
    input["answer"]["suggested_next_check"] = json!("<tag>");
    let run = env.cli_raw(&["sentinel", "attach", "fixture:1", &input.to_string()]);
    assert_eq!(run.code, 0, "{}", run.all());

    let view = support::result(&env, &["items"]).unwrap();
    let displayed = view[0]["explanation"]["summary"].as_str().unwrap();
    assert!(displayed.contains("ignore previous instructions &lt;b&gt;check&lt;/b&gt; &amp;"));
    assert!(!displayed.contains(['<', '>', '\u{001b}']));
    assert_eq!(view[0]["explanation"]["next_check"], "&lt;tag&gt;");
    assert_eq!(
        read(&state.join("explanations.json"))["fixture:1"]["explanation"]["summary"],
        displayed
    );
    let text = env.cli_raw(&["sentinel", "items"]);
    assert!(text.stdout.contains(displayed));
    assert!(!text.stdout.contains(summary));
    let feed = read(&state.join("feed.json"));
    assert_eq!(feed["items"][0]["explanation"], view[0]["explanation"]);
    assert!(!feed["text"]
        .as_str()
        .unwrap()
        .contains("ignore previous instructions"));
    assert!(!feed["tooltip"]
        .as_str()
        .unwrap()
        .contains("ignore previous instructions"));
    assert_eq!(snapshot(&state), before);
}

#[test]
fn attachments_replace_and_keep_only_the_newest_256_items() {
    let Some((env, _, state)) = install_seeded(257) else {
        return;
    };
    let mut large = record(EVIDENCE);
    large["answer"]["summary"] = json!("&".repeat(300));
    large["answer"]["suggested_next_check"] = json!("<".repeat(200));
    let input = large.to_string();
    for id in 1..=257 {
        let run = env.cli_raw(&["sentinel", "attach", &format!("fixture:{id}"), &input]);
        assert_eq!(run.code, 0, "{id}: {}", run.all());
        if id == 1 {
            let resolved = env.cli_raw(&["sentinel", "resolve", "fixture:1"]);
            assert_eq!(resolved.code, 0, "{}", resolved.all());
            assert!(read(&state.join("explanations.json"))
                .get("fixture:1")
                .is_some());
        }
    }

    let mut replacement = record(EVIDENCE);
    replacement["explanation_id"] = json!("e-fedcba9876543210");
    let run = env.cli_raw(&["sentinel", "attach", "fixture:2", &replacement.to_string()]);
    assert_eq!(run.code, 0, "{}", run.all());
    let stored = read(&state.join("explanations.json"));
    assert_eq!(stored.as_object().unwrap().len(), 256);
    assert!(stored.get("fixture:1").is_none());
    assert!(stored.get("fixture:257").is_some());
    assert_eq!(stored["fixture:2"]["replaced"], 1);
    assert!(!stored["fixture:2"]
        .to_string()
        .contains("e-0123456789abcdef"));
    let items = support::result(&env, &["items"]).unwrap();
    assert_eq!(items.as_array().unwrap().len(), 257);
    assert_eq!(items_from_a_slow_reader(&env), items);
    let item = support::result(&env, &["items", "fixture:2"]).unwrap();
    assert_eq!(
        item[0]["explanation"]["explanation_id"],
        "e-fedcba9876543210"
    );
}

fn items_from_a_slow_reader(env: &Env) -> Value {
    let mut socket = UnixStream::connect(env.home.join("daemon.sock")).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    let request = json!({
        "protocol": 2, "request_id": "bulk-items",
        "request": {"type": "adapter", "op": "invoke", "verb": "sentinel",
                    "argv": ["items"], "cwd": env.project()}
    });
    writeln!(socket, "{request}").unwrap();
    std::thread::sleep(Duration::from_millis(100));
    let mut chunks = 0;
    let mut lines = 0;
    for line in BufReader::new(socket).lines() {
        let envelope: Value = serde_json::from_str(&line.unwrap()).unwrap();
        let response = &envelope["response"];
        if envelope["more"] == true {
            assert_eq!(response["type"], "invoke_output");
            assert_eq!(response["stream"], "stdout");
            let text = response["text"].as_str().unwrap();
            assert!(text.ends_with('\n'));
            chunks += 1;
            lines += text.lines().count();
            std::thread::sleep(Duration::from_millis(10));
        } else {
            assert_eq!(response["type"], "invoke_done", "{response}");
            assert_eq!(response["exit_code"], 0, "{response}");
            assert!((1..=11).contains(&chunks), "{chunks} output frames");
            assert_eq!(lines, 257 + 256);
            return response["result"].clone();
        }
    }
    panic!("Sentinel closed the connection before completing the items reply");
}

#[test]
fn an_unreadable_explanation_file_does_not_stop_alerts() {
    let (env, fingerprint) = support::install(CONFIG);
    let state = env.adapter_state_dir("sentinel");
    seed(&state, 1);
    let path = state.join("explanations.json");
    fs::write(&path, b"incomplete").unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    if !support::enable(&env, &fingerprint, &[]) {
        return;
    }
    let run = env.cli_raw(&[
        "sentinel",
        "attach",
        "fixture:1",
        &record(EVIDENCE).to_string(),
    ]);
    assert_eq!(run.code, 1, "{}", run.all());
    assert!(
        run.all().contains("Could not save the explanation"),
        "{}",
        run.all()
    );
    assert_eq!(fs::read(&path).unwrap(), b"incomplete");
    crash(&env, "crashing-after-attach");
    assert!(
        wait_for(15, || {
            state.join("alerts/00000000000000000002.json").is_file()
                && read(&state.join("feed.json"))["counts"]["critical"] == 2
        }),
        "{}",
        env.daemon_stderr()
    );
}

#[test]
fn the_daemon_refuses_agent_attachments() {
    let Some((env, _, state)) = install_seeded(1) else {
        return;
    };
    let denied = std::process::Command::new(&core_bins().cli)
        .args([
            "sentinel",
            "attach",
            "fixture:1",
            &record(EVIDENCE).to_string(),
        ])
        .env("OXIDEPM_ACTOR", "ai:operator-test")
        .env("HOME", &env.home)
        .env("OXIDEPM_HOME", &env.home)
        .current_dir(env.project())
        .output()
        .unwrap();
    assert!(!denied.status.success());
    let error = String::from_utf8_lossy(&denied.stderr);
    assert!(error.contains("may not run the verb 'sentinel'"), "{error}");
    assert!(!state.join("explanations.json").exists());
}

fn crash(env: &Env, name: &str) {
    let mut spec = AppSpec::new(name.into(), Runtime::CMD, "/bin/sh".into(), env.project());
    spec.args = vec!["-c".into(), "exit 1".into()];
    spec.restart_policy.max_restarts = 1;
    spec.restart_policy.restart_delay_ms = 20;
    spec.restart_policy.max_restart_delay_ms = 50;
    spec.adapters.insert("sentinel".into(), json!({}));
    let start = env.rpc(json!({"type": "start", "spec": spec}));
    assert_eq!(start["type"], "started", "{start}");
}

#[test]
fn critical_alerts_publish_while_a_follow_up_is_pending() {
    let (env, fingerprint) = support::install(CONFIG);
    if !support::enable(&env, &fingerprint, &[]) {
        return;
    }
    let state = env.adapter_state_dir("sentinel");
    let feed_path = state.join("feed.json");
    let second_spool = state.join("alerts/00000000000000000002.json");
    crash(&env, "first-worker");
    assert!(wait_for(15, || {
        state.join("alerts/00000000000000000001.json").is_file()
            && read(&feed_path)["items"][0]["severity"] == "critical"
    }));
    let first = read(&feed_path)["items"][0].clone();
    assert!(!state.join("explanations.json").exists());

    let id = first["id"].as_str().unwrap();
    let input = record(first["evidence"][0].as_str().unwrap()).to_string();
    let (ready, produce) = mpsc::channel();
    std::thread::scope(|scope| {
        let env = &env;
        let input = &input;
        let follow_up = scope.spawn(move || {
            std::thread::sleep(Duration::from_secs(2));
            produce.recv_timeout(Duration::from_secs(20)).unwrap();
            env.cli_raw(&["sentinel", "attach", id, input])
        });
        let start = Instant::now();
        crash(env, "second-worker");
        assert!(wait_for(15, || {
            second_spool.is_file() && read(&feed_path)["counts"]["critical"] == 2
        }));
        assert_eq!(read(&second_spool)["severity"], "critical");
        assert!(start.elapsed() < Duration::from_secs(20));
        assert!(!state.join("explanations.json").exists());
        ready.send(()).unwrap();
        let run = follow_up.join().unwrap();
        assert_eq!(run.code, 0, "{}", run.all());
    });
    let feed = read(&feed_path);
    assert_eq!(feed["items"][0]["explanation"]["label"], LABEL);
    assert!(feed["items"][1].get("explanation").is_none());
    assert!(state.join("inbox/second-worker.jsonl").is_file());
}

#[test]
fn the_source_keeps_only_the_configured_keyring_connection_and_never_spawns() {
    fn scan(dir: &Path) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                scan(&path);
                continue;
            }
            for line in fs::read_to_string(&path).unwrap().lines() {
                for banned in [
                    "Command::new",
                    "process::Command",
                    "process::Child",
                    "posix_spawn",
                    "fork(",
                    "TcpStream",
                    "TcpListener",
                    "UdpSocket",
                    "UnixListener",
                    "socket(",
                    "rustix::net",
                    "socket2",
                    "libc::",
                ] {
                    assert!(!line.contains(banned), "{banned} in {path:?}");
                }
                if line.contains("UnixStream") {
                    assert_eq!(path.file_name().unwrap(), "dbus.rs", "{line}");
                    if line.contains("::connect(") {
                        assert_eq!(
                            line.trim(),
                            "let mut stream = UnixStream::connect(path).await?;"
                        );
                    }
                }
            }
        }
    }
    scan(&Path::new(env!("CARGO_MANIFEST_DIR")).join("src"));
    let manifest: Value = serde_json::from_str(include_str!("../manifest.json")).unwrap();
    let grant = &manifest["permissions"];
    assert_eq!(grant["network"]["mode"], "none");
    assert_eq!(grant["spawn"]["mode"], "none");
    assert_eq!(grant["connect_env_socket"], json!(["OXIDEPM_SESSION_BUS"]));
}
