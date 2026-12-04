//! The lane document over the sandboxed adapter's HTTP and CLI entry points.

mod support;

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{symlink, OpenOptionsExt, PermissionsExt};
use std::path::PathBuf;
use std::time::{Duration, UNIX_EPOCH};

use chrono::{DateTime, Utc};
use oxidepm_core::{AppSpec, Runtime};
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

fn start_running(env: &Env, name: &str, script: &str) {
    let reply = env.start_app(name, script, false);
    assert_eq!(reply["type"], "started", "{reply}");
    assert!(
        wait_for(20, || env.rpc(json!({"type": "status_snapshot"}))["apps"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["name"] == name && row["state"] == "running")),
        "{name} did not reach running"
    );
}

fn start_dependent(env: &Env, name: &str, dependency: &str) {
    let mut spec = AppSpec::new(
        name.into(),
        Runtime::CMD,
        "/bin/sleep".into(),
        env.project(),
    );
    spec.args = vec!["120".into()];
    spec.depends_on = vec![dependency.into()];
    spec.depends_timeout_secs = 120;
    let reply = env.rpc(json!({"type": "start", "spec": spec}));
    assert_eq!(reply["type"], "started", "{reply}");
}

fn stop(env: &Env, name: &str) {
    let reply = env.rpc(json!({"type": "stop", "selector": {"by": "name", "value": name}}));
    assert_eq!(reply["type"], "stopped", "{reply}");
}

#[test]
fn lanes_document_matches_the_schema() {
    let (env, port) = start("");
    start_running(&env, "active", "sleep 120");
    let record = json!({
        "schema": 1, "name": "queued", "waits_on": ["active"], "wait_reason": "no slot free",
        "last_commit": {"hash": "abc1234", "subject": "Start work", "at": "2026-11-30T20:00:00Z"},
        "verdict": {"state": "pending"}
    });
    let file_schema = serde_json::from_str(include_str!("../schemas/lane.schema.json")).unwrap();
    schema::check(&file_schema, &record).unwrap();
    write_lane(&env, "queued.json", &record);

    let doc = document(port);
    let response_schema =
        serde_json::from_str(include_str!("../schemas/lanes-document.schema.json")).unwrap();
    schema::check(&response_schema, &doc).unwrap();
    DateTime::parse_from_rfc3339(doc["generated_at"].as_str().unwrap()).unwrap();
    assert!(lane(&doc, "active")["tree"].is_object(), "{doc}");
    assert_eq!(doc["sources"]["daemon"], "ok");
}

#[test]
fn every_lane_that_is_not_running_has_a_wait_reason() {
    let (env, port) = start("");
    start_running(&env, "stopped", "sleep 120");
    start_running(&env, "held", "sleep 120");
    stop(&env, "stopped");
    stop(&env, "held");
    let hold = env.cli(&["hold", "held", "--reason", "maintenance", "--for", "1h"]);
    assert_eq!(hold.code, 0, "{}", hold.all());
    let held = env.start_app("held", "sleep 120", false);
    assert_eq!(held["status"], "waiting", "{held}");
    start_dependent(&env, "dependent", "held");
    let mut wait_reason = Value::Null;
    assert!(
        wait_for(20, || {
            let snapshot = env.rpc(json!({"type": "status_snapshot"}));
            wait_reason = snapshot["apps"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["name"] == "dependent")
                .map(|row| row["wait_reason"].clone())
                .unwrap_or(Value::Null);
            wait_reason
                .as_str()
                .is_some_and(|reason| reason.contains("held"))
        }),
        "dependency wait reason: {wait_reason}"
    );
    write_lane(
        &env,
        "queued.json",
        &json!({"schema": 1, "name": "queued", "state": "queued"}),
    );

    let doc = document(port);
    assert_eq!(lane(&doc, "stopped")["state"], "stopped");
    assert_eq!(lane(&doc, "stopped")["wait_reason"], "stopped on request");
    assert_eq!(lane(&doc, "held")["state"], "waiting");
    assert_eq!(lane(&doc, "held")["wait_reason"], "maintenance");
    DateTime::parse_from_rfc3339(lane(&doc, "held")["hold_until"].as_str().unwrap()).unwrap();
    let dependent = lane(&doc, "dependent");
    assert_eq!(dependent["state"], "waiting");
    assert_eq!(dependent["wait_reason"], wait_reason);
    assert_eq!(lane(&doc, "queued")["wait_reason"], "no reason recorded");
    for row in doc["lanes"].as_array().unwrap() {
        assert_ne!(row["state"], "running");
        assert!(
            !row["wait_reason"].as_str().unwrap().trim().is_empty(),
            "{row}"
        );
    }
}

#[test]
fn a_lane_file_adds_project_agent_commit_and_verdict() {
    let (env, port) = start("");
    start_running(&env, "build", "sleep 120");
    let commit =
        json!({"hash": "c0ffee", "subject": "Finish the build", "at": "2026-11-30T20:00:00Z"});
    let verdict = json!({"state": "pass", "link": "checks/build-12"});
    write_lane(
        &env,
        "a-runner-record.json",
        &json!({
            "schema": 1, "name": "build", "project": "oxidepm", "agent": "worker",
            "state": "done", "last_commit": commit, "verdict": verdict
        }),
    );

    let doc = document(port);
    let row = lane(&doc, "build");
    assert!(row["id"].is_number(), "{row}");
    assert_eq!(row["state"], "running");
    assert_eq!(row["project"], "oxidepm");
    assert_eq!(row["agent"], "worker");
    assert_eq!(row["last_commit"], commit);
    assert_eq!(row["verdict"], verdict);
}

#[test]
fn a_stale_lane_file_is_marked_with_stale_since() {
    let (env, port) = start("[lanes]\nstale_after_secs = 45\n");
    let path = write_lane(&env, "old.json", &json!({"schema": 1, "name": "old"}));
    let modified = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    fs::File::open(path)
        .unwrap()
        .set_modified(modified)
        .unwrap();
    write_lane(&env, "fresh.json", &json!({"schema": 1, "name": "fresh"}));
    let doc = document(port);
    let stale_since =
        DateTime::parse_from_rfc3339(lane(&doc, "old")["stale_since"].as_str().unwrap())
            .unwrap()
            .with_timezone(&Utc);
    assert_eq!(
        stale_since,
        DateTime::<Utc>::from(modified + Duration::from_secs(45))
    );
    assert!(lane(&doc, "fresh")["stale_since"].is_null());
}

#[test]
fn symlinked_oversize_and_group_writable_lane_files_are_ignored_and_counted() {
    let (env, port) = start("");
    let valid = write_lane(&env, "valid.json", &json!({"schema": 1, "name": "valid"}));
    symlink(&valid, valid.with_file_name("link.json")).unwrap();

    let large = write_lane(
        &env,
        "large.json",
        &json!({"schema": 1, "name": "large", "agent": "x".repeat(256 * 1024)}),
    );
    assert!(fs::metadata(large).unwrap().len() > 256 * 1024);
    let group = write_lane(&env, "group.json", &json!({"schema": 1, "name": "group"}));
    fs::set_permissions(group, fs::Permissions::from_mode(0o660)).unwrap();

    let doc = document(port);
    assert_eq!(doc["sources"]["lanes"]["files"], 1, "{doc}");
    assert_eq!(doc["sources"]["lanes"]["rejected"], 3, "{doc}");
    assert_eq!(doc["lanes"].as_array().unwrap().len(), 1);
    assert_eq!(doc["lanes"][0]["name"], "valid");
}

#[test]
fn secret_looking_keys_are_dropped_and_counted() {
    let (env, port) = start("");
    write_lane(
        &env,
        "clean.json",
        &json!({
            "schema": 1, "name": "line\nbreak", "project": "é".repeat(2000),
            "API_Key": "fixture-value", "AuthorizationHeader": "fixture-value",
            "last_commit": {
                "hash": "a123", "subject": "Check\r\u{1b} output", "at": "2026-11-30T20:00:00Z",
                "access_TOKEN": {"PRIVATE_KEY": "fixture-value"}
            },
            "verdict": {"state": "pass", "link": "checks/build", "previousCredential": "fixture-value"}
        }),
    );
    let doc = document(port);
    assert_eq!(doc["sources"]["lanes"]["redacted_keys"], 5, "{doc}");
    assert_eq!(doc["sources"]["lanes"]["files"], 1, "{doc}");
    assert_eq!(doc["sources"]["lanes"]["rejected"], 0, "{doc}");
    assert!(!doc.to_string().contains("fixture-value"), "{doc}");
    let row = lane(&doc, "linebreak");
    assert_eq!(row["last_commit"]["subject"], "Check output");
    assert_eq!(row["project"].as_str().unwrap().len(), 2048);
}

#[test]
fn edges_follow_waits_on() {
    let (env, port) = start("");
    start_running(&env, "compile", "sleep 120");
    start_dependent(&env, "test", "compile");
    write_lane(
        &env,
        "checks.json",
        &json!({"schema": 1, "name": "test", "waits_on": ["compile", "lint", "lint"]}),
    );
    let doc = document(port);
    assert_eq!(lane(&doc, "test")["waits_on"], json!(["compile", "lint"]));
    assert_eq!(
        doc["edges"],
        json!([{"from": "test", "to": "compile"}, {"from": "test", "to": "lint"}])
    );
}

#[test]
fn stuck_is_true_only_for_a_silent_running_lane() {
    let (env, port) = start("[lanes]\nstuck_after_secs = 30\n");
    start_running(&env, "silent", "sleep 120");
    start_running(&env, "noisy", "while :; do echo alive; sleep 1; done");
    start_running(&env, "stopped", "sleep 120");
    stop(&env, "stopped");
    write_lane(
        &env,
        "file-only.json",
        &json!({"schema": 1, "name": "file-only", "state": "running"}),
    );

    let mut last = None;
    assert!(
        wait_for_at_interval(60, Duration::from_millis(500), || {
            let reply = api(port, "GET", "/api/lanes", "");
            let stuck = reply.status == 200 && lane(&reply.json(), "silent")["stuck"] == true;
            last = Some(reply);
            stuck
        }),
        "the silent lane did not become stuck: {last:?}"
    );
    let doc = last.expect("the last lane response").json();
    assert_eq!(lane(&doc, "silent")["state"], "running");
    assert!(
        lane(&doc, "silent")["last_output_secs"].as_u64().unwrap() >= 30,
        "{doc}"
    );
    assert_eq!(lane(&doc, "noisy")["state"], "running");
    assert!(
        lane(&doc, "noisy")["last_output_secs"].as_u64().unwrap() < 30,
        "{doc}"
    );
    for name in ["noisy", "stopped", "file-only"] {
        assert_eq!(lane(&doc, name)["stuck"], false, "{doc}");
    }
}

#[test]
fn the_route_needs_the_key_and_the_right_host() {
    let (_env, port) = start("");
    let unkeyed = api_with(port, "GET", "/api/lanes", &[], "");
    assert_eq!(unkeyed.status, 401, "{}", unkeyed.body);
    let bad_host = request_with(
        &format!("127.0.0.1:{port}"),
        "GET",
        "/api/lanes",
        Some("wrong.invalid"),
        &[("X-API-Key", KEY)],
        "",
    )
    .unwrap();
    assert_eq!(bad_host.status, 403, "{}", bad_host.body);
    assert_eq!(document(port)["sources"]["lanes"]["status"], "missing");
}

#[test]
fn the_verb_reports_a_document_over_the_protocol_limit() {
    let (env, port) = start("");
    for id in 0..130 {
        write_lane(
            &env,
            &format!("lane-{id}.json"),
            &json!({"schema": 1, "name": format!("lane-{id}"), "project": "x".repeat(2048)}),
        );
    }
    let run = env.cli(&["web", "lanes", "--json"]);
    assert_ne!(run.code, 0, "{}", run.all());
    assert!(run.stdout.contains("too large"), "{}", run.all());
    assert_eq!(document(port)["sources"]["lanes"]["files"], 130);
}
