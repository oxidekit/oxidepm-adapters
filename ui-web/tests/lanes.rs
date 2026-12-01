//! The lane document over the sandboxed adapter's HTTP and CLI entry points.

mod support;

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;

use serde_json::{json, Value};
use support::*;

fn start(extra: &str) -> (Env, u16) {
    let port = free_port();
    let env = Env::new(port, extra);
    assert!(
        wait_for(20, || listening(port)),
        "the adapter does not listen: {}\n{}",
        env.adapter_stderr(),
        env.daemon_stderr()
    );
    (env, port)
}

fn write_lane(env: &Env, filename: &str, data: &Value) -> PathBuf {
    let dir = env.state_dir().join("sources/lanes");
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join(filename);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .unwrap();
    write!(file, "{data}").unwrap();
    path
}

fn document(port: u16) -> Value {
    let reply = api(port, "GET", "/api/lanes", "");
    assert_eq!(reply.status, 200, "{}", reply.body);
    reply.json()
}

fn lane<'a>(document: &'a Value, name: &str) -> &'a Value {
    document["lanes"]
        .as_array()
        .and_then(|rows| rows.iter().find(|row| row["name"] == name))
        .unwrap_or_else(|| panic!("missing lane {name}: {document}"))
}

#[test]
fn a_file_only_lane_is_listed_as_queued_with_its_reason() {
    let (env, port) = start("");
    write_lane(
        &env,
        "queued.json",
        &json!({"schema": 1, "name": "queued", "state": "queued", "wait_reason": "no slot free"}),
    );
    let doc = document(port);
    assert_eq!(doc["sources"]["lanes"]["status"], "ok", "{doc}");
    assert_eq!(doc["sources"]["lanes"]["files"], 1, "{doc}");
    let queued = lane(&doc, "queued");
    assert!(queued["id"].is_null());
    assert_eq!(queued["state"], "queued");
    assert_eq!(queued["wait_reason"], "no slot free");
}

#[test]
fn the_verb_prints_the_same_document() {
    let (env, port) = start("");
    write_lane(
        &env,
        "queued.json",
        &json!({"schema": 1, "name": "queued", "agent": "worker", "wait_reason": "no slot free"}),
    );
    let run = env.cli(&["web", "lanes"]);
    assert_eq!(run.code, 0, "{}", run.all());
    assert_eq!(run.stdout, "queued  queued  worker  no slot free\n");

    let run = env.cli(&["web", "lanes", "--json"]);
    assert_eq!(run.code, 0, "{}", run.all());
    let mut reply: Value = serde_json::from_str(&run.stdout).unwrap();
    assert_eq!(reply["exit_code"], 0, "{reply}");
    let mut cli = reply["result"].take();
    assert!(cli["generated_at"].is_string());
    let mut http = document(port);
    http.as_object_mut().unwrap().remove("generated_at");
    cli.as_object_mut().unwrap().remove("generated_at");
    assert_eq!(cli, http);
}

#[test]
fn the_verb_fails_clearly_when_the_daemon_is_down() {
    let (mut env, _) = start("");
    env.shutdown();
    let run = env.cli(&["web", "lanes"]);
    assert_ne!(run.code, 0, "{}", run.all());
    assert!(
        run.all()
            .to_ascii_lowercase()
            .contains("daemon is not running"),
        "{}",
        run.all()
    );
}
