//! Sentinel items and the question inbox through the sandboxed web adapter.

mod support;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::time::{Duration, UNIX_EPOCH};

use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use support::*;

const ITEMS: &str = "/api/items";
const QUESTIONS: &str = "/api/questions";
const NEW: &str = "2099-01-01T12:00:00Z";
const OLD: &str = "2001-01-01T12:00:00Z";
const APPROVAL: &str = "apr_0123456789abcdef0123456789abcdef";

fn start() -> (Env, u16) {
    let port = free_port();
    let env = Env::new(
        port,
        "[sources.items]\nstale_after_secs = 10\n[sources.questions]\nstale_after_secs = 10\n",
    );
    assert!(
        wait_for(20, || listening(port)),
        "the adapter does not listen: {}\n{}",
        env.adapter_stderr(),
        env.daemon_stderr()
    );
    (env, port)
}

fn write_source(env: &Env, name: &str, bytes: impl AsRef<[u8]>) -> fs::File {
    let dir = env.state_dir().join("sources");
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join(name);
    fs::write(&path, bytes).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    fs::File::open(path).unwrap()
}

fn write_lines(env: &Env, name: &str, rows: &[Value]) -> fs::File {
    let mut contents = String::new();
    for row in rows {
        contents.push_str(&row.to_string());
        contents.push('\n');
    }
    write_source(env, name, contents)
}

fn get(port: u16, route: &str) -> Value {
    let reply = api(port, "GET", route, "");
    assert_eq!(reply.status, 200, "{route}: {}", reply.body);
    reply.json()
}

fn item() -> Value {
    json!({
        "id": "tree_ram:17", "kind": "tree_ram", "severity": "warning",
        "subject": 17, "label": "worker", "value": 512, "detail": "private detail",
        "feedback": null, "evidence_ids": ["sample-1"], "first_seen": 1000, "last_seen": 2000
    })
}

fn question(id: &str, at: &str) -> Value {
    json!({
        "id": id, "text": "Which build?", "options": ["debug", "release"],
        "recommended_default": "debug", "timeout_secs": 60, "kind": "choice",
        "status": "answered", "asked_by": "build runner", "asked_at": at
    })
}

fn answer(id: &str) -> Value {
    json!({
        "id": id, "answer": "debug", "kind": "option", "actor": "human:web", "at": NEW
    })
}

fn check_contract(schema: &str, reply: &Value) {
    let schema = serde_json::from_str(schema).unwrap();
    schema::check(&schema, reply).unwrap();
}

#[test]
fn items_match_the_schema() {
    let (env, port) = start();
    let open = item();
    let mut resolved = item();
    resolved["feedback"] = json!("resolved");
    resolved["value"] = json!("unknown");
    let mut wrong = item();
    wrong["feedback"] = json!("wrong");
    wrong["explanation"] = json!("Memory grew after the build.");
    let source = json!([open, resolved, wrong]);
    check_contract(include_str!("../schemas/items-source.schema.json"), &source);
    write_source(&env, "items.json", source.to_string());

    let reply = get(port, ITEMS);
    check_contract(include_str!("../schemas/items.schema.json"), &reply);
    assert_eq!(reply["status"], "ok");
    assert_eq!(
        reply["data"]["items"][0],
        json!({
            "id": "tree_ram:17", "kind": "tree_ram", "severity": "warning",
            "label": "worker", "reading": 512, "state": "open",
            "evidence_ids": ["sample-1"], "first_seen": 1000, "last_seen": 2000
        })
    );
    assert_eq!(reply["data"]["items"][1]["state"], "resolved");
    assert_eq!(reply["data"]["items"][1]["reading"], Value::Null);
    assert_eq!(reply["data"]["items"][2]["state"], "wrong");
    assert_eq!(
        reply["data"]["items"][2]["explanation"],
        "Memory grew after the build."
    );
}

#[test]
fn unknown_fields_and_secret_keys_are_dropped() {
    let (env, port) = start();
    let mut source = item();
    source["arbitrary"] = json!({"accessToken": "hidden"});
    source["private_key"] = json!("hidden");
    write_source(&env, "items.json", json!([source]).to_string());
    let row = &get(port, ITEMS)["data"]["items"][0];
    assert_eq!(row.as_object().unwrap().len(), 9);
    for name in ["arbitrary", "private_key", "subject", "detail"] {
        assert!(row.get(name).is_none(), "{row}");
    }

    let mut source = question("build", NEW);
    source["arbitrary"] = json!("hidden");
    source["api_key"] = json!("hidden");
    write_lines(&env, "questions.jsonl", &[source]);
    let reply = get(port, QUESTIONS);
    assert_eq!(reply["data"]["questions"][0]["id"], "build");
    assert!(!reply.to_string().contains("hidden"));
}

#[test]
fn item_text_is_cleaned() {
    let (env, port) = start();
    let mut source = item();
    source["label"] = json!("worker\u{202e}\r\x1b[31m red\x1b[0m");
    source["evidence_ids"] = json!(["sample\u{2066}-1\u{2069}"]);
    source["explanation"] = json!("Memory\x1b]0;title\x07\u{009b}2K grew\x1b(0.\x1b(B");
    write_source(&env, "items.json", json!([source]).to_string());
    let row = &get(port, ITEMS)["data"]["items"][0];
    assert_eq!(row["label"], "worker red");
    assert_eq!(row["evidence_ids"], json!(["sample-1"]));
    assert_eq!(row["explanation"], "Memory grew.");
}

#[test]
fn more_than_200_items_are_cut() {
    let (env, port) = start();
    let rows: Vec<_> = (0..205)
        .map(|i| {
            let mut row = item();
            row["id"] = json!(format!("tree_ram:{i}"));
            row
        })
        .collect();
    write_source(&env, "items.json", json!(rows).to_string());
    let reply = get(port, ITEMS);
    let rows = reply["data"]["items"].as_array().unwrap();
    assert_eq!(rows.len(), 200);
    assert_eq!(rows[199]["id"], "tree_ram:199");
}

#[test]
fn questions_match_the_schema() {
    let (env, port) = start();
    let question = question("build", NEW);
    check_contract(
        include_str!("../schemas/question-record.schema.json"),
        &question,
    );
    write_lines(&env, "questions.jsonl", &[question]);
    let schema = include_str!("../schemas/questions.schema.json");
    let reply = get(port, QUESTIONS);
    check_contract(schema, &reply);
    assert_eq!(reply["status"], "ok");
    assert_eq!(reply["data"]["questions"][0]["status"], "open");
    let answer = answer("build");
    check_contract(
        include_str!("../schemas/answer-record.schema.json"),
        &answer,
    );
    write_lines(&env, "answers.jsonl", &[answer]);
    check_contract(schema, &get(port, QUESTIONS));
}

#[test]
fn invalid_lines_are_skipped_and_counted() {
    let (env, port) = start();
    let mut bytes = b"invalid\n".repeat(3);
    for i in 0..198 {
        bytes.extend_from_slice(question(&format!("q-{i}"), NEW).to_string().as_bytes());
        bytes.push(b'\n');
    }
    bytes.extend_from_slice(b"\xff\n{}\n");
    write_source(&env, "questions.jsonl", bytes);
    write_source(&env, "answers.jsonl", b"invalid\n");
    let reply = get(port, QUESTIONS);
    assert_eq!(reply["status"], "ok");
    assert_eq!(reply["data"]["skipped"], 3);
    let rows = reply["data"]["questions"].as_array().unwrap();
    assert_eq!(rows.len(), 198);
    assert_eq!(rows[0]["id"], "q-197");
}

#[test]
fn question_text_and_options_are_cleaned_and_capped() {
    let (env, port) = start();
    let mut row = question("build", NEW);
    row["text"] = json!(format!("\x1b[31m\u{061c}\n{}", "🌱".repeat(1001)));
    row["options"] = json!(vec![
        format!("\x1b[0m\u{200f}\u{0007}{}", "é".repeat(121));
        9
    ]);
    row["recommended_default"] = row["options"][0].clone();
    row["asked_by"] = json!(format!("\r\u{2069}{}", "o".repeat(65)));
    write_lines(&env, "questions.jsonl", &[row]);
    let reply = get(port, QUESTIONS);
    let row = &reply["data"]["questions"][0];
    assert_eq!(row["text"], "🌱".repeat(1000));
    assert_eq!(row["options"], json!(vec!["é".repeat(120); 8]));
    assert_eq!(row["recommended_default"], "é".repeat(120));
    assert_eq!(row["asked_by"], "o".repeat(64));
}

#[test]
fn answered_and_expired_status_are_derived() {
    let (env, port) = start();
    write_lines(
        &env,
        "questions.jsonl",
        &[
            question("expired", OLD),
            question("answered", OLD),
            question("new-open", NEW),
            question("older-open", "2098-01-01T12:00:00Z"),
        ],
    );
    let mut answers = vec![answer("answered")];
    answers.extend((0..200).map(|i| answer(&format!("other-{i}"))));
    write_lines(&env, "answers.jsonl", &answers);
    let reply = get(port, QUESTIONS);
    let rows = reply["data"]["questions"].as_array().unwrap();
    let summary: Vec<_> = rows
        .iter()
        .map(|row| (&row["id"], &row["status"]))
        .collect();
    assert_eq!(
        summary,
        [
            (&json!("new-open"), &json!("open")),
            (&json!("older-open"), &json!("open")),
            (&json!("answered"), &json!("answered")),
            (&json!("expired"), &json!("expired")),
        ]
    );
    assert_eq!(rows[2]["answer"], "debug");
    assert_eq!(rows[2]["answered_by"], "human:web");
    assert_eq!(rows[2]["answered_at"], NEW);
}

#[test]
fn approval_questions_are_read_only_and_name_the_terminal_command() {
    let (env, port) = start();
    let mut approval = question(APPROVAL, NEW);
    approval["kind"] = json!("approval");
    write_lines(&env, "questions.jsonl", &[approval]);
    let reply = get(port, QUESTIONS);
    let row = &reply["data"]["questions"][0];
    assert_eq!(
        row["decide_with"],
        format!("oxidepm approvals approve {APPROVAL}")
    );
    assert_eq!(row["status"], "open");

    write_lines(&env, "answers.jsonl", &[answer(APPROVAL)]);
    let reply = get(port, QUESTIONS);
    let row = &reply["data"]["questions"][0];
    assert_eq!(row["status"], "answered");
    assert_eq!(row["answered_by"], "human:web");
    assert_eq!(row["answered_at"], NEW);
    assert!(row.get("answer").is_none(), "{row}");
    check_contract(include_str!("../schemas/questions.schema.json"), &reply);
    assert_eq!(api(port, "POST", QUESTIONS, "{}").status, 405);
}

#[test]
fn a_missing_source_is_unavailable() {
    let (_env, port) = start();
    assert_eq!(
        get(port, ITEMS),
        json!({
            "status": "unavailable", "stale_since": null, "data": {"items": []}
        })
    );
    assert_eq!(
        get(port, QUESTIONS),
        json!({
            "status": "unavailable", "stale_since": null, "data": {"questions": [], "skipped": 0}
        })
    );
}

#[test]
fn stale_sources_keep_their_data_and_report_the_modification_time() {
    let (env, port) = start();
    let modified = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    let items = write_source(&env, "items.json", json!([item()]).to_string());
    let questions = write_lines(&env, "questions.jsonl", &[question("build", NEW)]);
    for file in [items, questions] {
        file.set_modified(modified).unwrap();
    }
    for route in [ITEMS, QUESTIONS] {
        let reply = get(port, route);
        assert_eq!(reply["status"], "ok");
        assert_eq!(reply["stale_since"], json!(DateTime::<Utc>::from(modified)));
    }
}

#[test]
fn both_routes_need_key_and_host() {
    let (_env, port) = start();
    let addr = format!("127.0.0.1:{port}");
    for path in [ITEMS, QUESTIONS] {
        let (_, status) = GET_ROUTES.iter().find(|(route, _)| *route == path).unwrap();
        assert_eq!(api_with(port, "GET", path, &[], "").status, *status);
        assert_eq!(
            api_with(port, "GET", path, &[("X-API-Key", "wrong-key")], "").status,
            *status
        );
        assert_eq!(
            request_with(
                &addr,
                "GET",
                path,
                Some("wrong.invalid"),
                &[("X-API-Key", KEY)],
                ""
            )
            .unwrap()
            .status,
            403
        );
        assert_eq!(get(port, path)["status"], "unavailable");
    }
}
