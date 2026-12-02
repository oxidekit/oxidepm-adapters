//! Owner answers through the sandboxed web adapter.

mod support;

use std::fs::{self, File};
use std::io::{BufRead, BufReader, Seek, SeekFrom, Write};
use std::os::unix::fs::{symlink, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::time::Duration;

use chrono::{DateTime, Utc};
use rustix::fs::{flock, FlockOperation};
use serde_json::{json, Value};
use support::inbox::*;
use support::*;

const CONFIRM: &str = "/api/confirm";
const ANSWER: &str = "/api/questions/build/answer";
const DEFAULT: &str = "/api/questions/build/accept-default";
const DEBUG: &str = r#"{"answer":"debug"}"#;
const RELEASE: &str = r#"{"answer":"release"}"#;

fn start() -> (Env, u16) {
    start_web("")
}

fn seed(env: &Env) {
    write_lines(env, "questions.jsonl", &[question("build", NEW)]);
}

fn mint(port: u16, key: &str) -> String {
    let response = api_with(port, "POST", CONFIRM, &[("X-API-Key", key)], "");
    assert_eq!(response.status, 200, "{}", response.body);
    assert_eq!(response.header("cache-control"), Some("no-store"));
    let data = response.json();
    assert_eq!(data["expires_in"], 300);
    let token = data["confirm"].as_str().unwrap();
    assert_eq!(token.len(), 32);
    assert!(token.bytes().all(|c| c.is_ascii_hexdigit()));
    token.to_string()
}

fn with_token(port: u16, route: &str, key: &str, token: &str, body: &str) -> Http {
    api_with(
        port,
        "POST",
        route,
        &[("X-API-Key", key), ("X-OXD-Confirm", token)],
        body,
    )
}

fn post(port: u16, route: &str, body: &str) -> Http {
    with_token(port, route, KEY, &mint(port, KEY), body)
}

fn refusal(reply: Http, status: u16, code: &str) -> Value {
    assert_eq!(reply.status, status, "{}", reply.body);
    assert_eq!(reply.header("cache-control"), Some("no-store"));
    let value = reply.json();
    assert_eq!(value["success"], false);
    assert!(value["data"].is_null());
    assert_eq!(value["code"], code, "{value}");
    value
}

fn json_lines(file: &std::path::Path) -> Vec<Value> {
    fs::read_to_string(file)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn audit(env: &Env) -> Vec<Value> {
    json_lines(&env.state_dir().join("audit.jsonl"))
}

fn assert_event(events: &[Value], route: &str, outcome: &str, reason: &str) {
    assert!(
        events.iter().any(|event| {
            event["route"] == route && event["outcome"] == outcome && event["reason"] == reason
        }),
        "missing {route}/{outcome}/{reason} in {events:?}"
    );
}

#[test]
fn question_posts_require_host_key_and_origin() {
    let (env, port) = start_web("origin = \"http://owner.example\"\n");
    let addr = format!("127.0.0.1:{port}");
    let headers = [("X-API-Key", KEY)];
    for (name, path) in [
        ("confirm", CONFIRM),
        ("answer", ANSWER),
        ("accept-default", DEFAULT),
    ] {
        refusal(
            request_with(&addr, "POST", path, Some("unlisted.invalid"), &headers, "").unwrap(),
            403,
            "E_HOST_REFUSED",
        );
        refusal(api_with(port, "POST", path, &[], ""), 401, "E_KEY_REQUIRED");
        refusal(
            api_with(port, "POST", path, &[("X-API-Key", "unrecognized")], ""),
            401,
            "E_KEY_REQUIRED",
        );
        refusal(
            api_with(
                port,
                "POST",
                path,
                &[("X-API-Key", KEY), ("Origin", "http://foreign.invalid")],
                "",
            ),
            403,
            "E_ORIGIN_REFUSED",
        );
        refusal(
            api_with(
                port,
                "POST",
                path,
                &[
                    ("Upgrade", "websocket"),
                    ("Sec-WebSocket-Protocol", &format!("oxidepm-key.{KEY}")),
                ],
                "",
            ),
            401,
            "E_KEY_REQUIRED",
        );
        let events = audit(&env);
        for code in ["E_HOST_REFUSED", "E_KEY_REQUIRED", "E_ORIGIN_REFUSED"] {
            assert_event(&events, name, "refused", code);
        }
    }
    let trusted = api_with(
        port,
        "POST",
        CONFIRM,
        &[("X-API-Key", KEY), ("Origin", "http://owner.example")],
        "",
    );
    assert_eq!(trusted.status, 200, "{}", trusted.body);
    assert_eq!(
        trusted.header("access-control-allow-origin"),
        Some("http://owner.example")
    );
}

#[test]
fn declared_agents_cannot_mint_or_submit() {
    let (env, port) = start();
    seed(&env);
    let token = mint(port, KEY);
    for (route, body) in [(CONFIRM, ""), (ANSWER, DEBUG), (DEFAULT, "")] {
        for claim in [
            "ai:batch",
            "agent:batch",
            "system:batch",
            "owner",
            "human:",
            "human:one,two",
        ] {
            refusal(
                api_with(
                    port,
                    "POST",
                    route,
                    &[
                        ("X-API-Key", KEY),
                        ("X-OXD-Confirm", &token),
                        ("X-OXD-Actor", claim),
                    ],
                    body,
                ),
                403,
                "E_ACTOR_REFUSED",
            );
        }
        refusal(
            api_with(
                port,
                "POST",
                route,
                &[
                    ("X-API-Key", KEY),
                    ("X-OXD-Confirm", &token),
                    ("X-OXD-Actor", "human:first"),
                    ("X-OXD-Actor", "human:second"),
                ],
                body,
            ),
            403,
            "E_ACTOR_REFUSED",
        );
    }
    assert!(!source_path(&env, "answers.jsonl").exists());
    let accepted = api_with(
        port,
        "POST",
        ANSWER,
        &[
            ("X-API-Key", KEY),
            ("X-OXD-Confirm", &token),
            ("X-OXD-Actor", "human:operator"),
        ],
        DEBUG,
    );
    assert_eq!(accepted.status, 200, "{}", accepted.body);
    assert_eq!(accepted.json()["data"]["answered_by"], "human:web");
    let events = audit(&env);
    for name in ["confirm", "answer", "accept-default"] {
        assert_event(&events, name, "refused", "E_ACTOR_REFUSED");
    }
}

#[test]
fn an_agent_socket_has_no_question_write_path() {
    let (env, port) = start();
    seed(&env);
    let path = env.home.join("agent.sock");
    assert!(wait_for(5, || path.exists()), "agent socket unavailable");
    for argv in [vec!["answer", "build", "debug"], vec!["new-key"]] {
        let mut stream = UnixStream::connect(&path).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        writeln!(
            stream,
            "{}",
            json!({
                "protocol": 2, "request_id": "test", "actor": "human:operator",
                "request": {"type": "adapter", "op": "invoke", "verb": "web", "argv": argv, "cwd": env.project()}
            })
        ).unwrap();
        let mut line = String::new();
        BufReader::new(stream).read_line(&mut line).unwrap();
        let reply: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(reply["response"]["code"], "E_POLICY_DENIED", "{reply}");
    }
    assert!(!source_path(&env, "answers.jsonl").exists());
    assert_eq!(
        get(port, QUESTIONS)["data"]["questions"][0]["status"],
        "open"
    );
}

#[test]
fn missing_confirmation_is_refused_and_audited() {
    let (env, port) = start();
    refusal(api(port, "POST", ANSWER, DEBUG), 403, "E_CONFIRM_REQUIRED");
    assert_event(&audit(&env), "answer", "refused", "E_CONFIRM_REQUIRED");
    assert_eq!(api(port, "POST", CONFIRM, "").status, 200);
}

#[test]
fn a_valid_answer_is_appended_and_joined() {
    let (env, port) = start();
    seed(&env);
    let initial = get(port, QUESTIONS);
    let row = &initial["data"]["questions"][0];
    assert_eq!(row["allow_text"], false);
    assert_eq!(row["can_answer"], true);
    assert_eq!(row["can_accept_default"], false);

    let response = post(port, ANSWER, RELEASE);
    assert_eq!(response.status, 200, "{}", response.body);
    let written = response.json();
    let rows = json_lines(&source_path(&env, "answers.jsonl"));
    assert_eq!(rows.len(), 1);
    check_contract(
        include_str!("../schemas/answer-record.schema.json"),
        &rows[0],
    );
    assert!(fs::read(source_path(&env, "answers.jsonl"))
        .unwrap()
        .ends_with(b"\n"));
    let at = &rows[0]["at"];
    assert_eq!(
        rows[0],
        json!({"id":"build","kind":"option","answer":"release","actor":"human:web","at":at})
    );
    assert_eq!(
        written,
        json!({"success":true,"data":{"id":"build","status":"answered","answered_by":"human:web","answered_at":at},"error":null})
    );
    let reply = get(port, QUESTIONS);
    check_contract(include_str!("../schemas/questions.schema.json"), &reply);
    let row = &reply["data"]["questions"][0];
    assert_eq!(row["status"], "answered");
    assert_eq!(row["answer"], "release");
    assert_eq!(row["answered_by"], "human:web");
    assert_eq!(row["answered_at"], *at);
    assert_eq!(row["can_answer"], false);
    assert_eq!(row["can_accept_default"], false);
    let events = audit(&env);
    assert_eq!(events[1]["outcome"], "authorized");
    assert_eq!(events[2]["outcome"], "succeeded");
    assert_event(&events, "answer", "authorized", "OK");
    assert_event(&events, "answer", "succeeded", "OK");
}

#[test]
fn repeated_and_concurrent_answers_append_once() {
    let (env, port) = start();
    seed(&env);
    let first = mint(port, KEY);
    let second = mint(port, KEY);
    let (a, b) = std::thread::scope(|scope| {
        let a = scope.spawn(|| with_token(port, ANSWER, KEY, &first, DEBUG));
        let b = scope.spawn(|| with_token(port, ANSWER, KEY, &second, RELEASE));
        (a.join().unwrap(), b.join().unwrap())
    });
    let (won, lost, answer) = if a.status == 200 {
        (a, b, "debug")
    } else {
        (b, a, "release")
    };
    assert_eq!(won.status, 200, "{}", won.body);
    refusal(lost, 409, "E_ALREADY_ANSWERED");
    refusal(post(port, ANSWER, DEBUG), 409, "E_ALREADY_ANSWERED");
    let rows = json_lines(&source_path(&env, "answers.jsonl"));
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["answer"], answer);
}

#[test]
fn an_existing_answer_is_preserved() {
    let (env, port) = start();
    seed(&env);
    let mut records = vec![answer("build")];
    records.extend((0..205).map(|n| answer(&format!("other-{n}"))));
    write_lines(&env, "answers.jsonl", &records);
    let file = source_path(&env, "answers.jsonl");
    let before = fs::read(&file).unwrap();
    refusal(post(port, ANSWER, RELEASE), 409, "E_ALREADY_ANSWERED");
    let outstanding = mint(port, KEY);
    env.restart_adapter(false);
    assert!(wait_for(20, || listening(port)));
    refusal(
        with_token(port, ANSWER, KEY, &outstanding, RELEASE),
        403,
        "E_CONFIRM_REQUIRED",
    );
    refusal(post(port, ANSWER, RELEASE), 409, "E_ALREADY_ANSWERED");
    assert_eq!(fs::read(&file).unwrap(), before);
    assert_eq!(
        get(port, QUESTIONS)["data"]["questions"][0]["answer"],
        "debug"
    );
}

#[test]
fn a_used_token_is_refused() {
    let (env, port) = start();
    seed(&env);
    let token = mint(port, KEY);
    let duplicate = api_with(
        port,
        "POST",
        ANSWER,
        &[
            ("X-API-Key", KEY),
            ("X-OXD-Confirm", &token),
            ("X-OXD-Confirm", &token),
        ],
        DEBUG,
    );
    refusal(duplicate, 403, "E_CONFIRM_REQUIRED");
    refusal(
        with_token(port, ANSWER, KEY, "00000000000000000000000000000000", DEBUG),
        403,
        "E_CONFIRM_REQUIRED",
    );
    refusal(
        with_token(port, ANSWER, KEY, &token, "{}"),
        400,
        "E_INVALID_ANSWER",
    );
    refusal(
        with_token(port, ANSWER, KEY, &token, DEBUG),
        403,
        "E_CONFIRM_REQUIRED",
    );
    assert!(!source_path(&env, "answers.jsonl").exists());
}

#[test]
fn rotating_the_key_invalidates_tokens() {
    let (env, port) = start();
    seed(&env);
    let old = mint(port, KEY);
    let run = env.cli(&["web", "new-key"]);
    assert_eq!(run.code, 0, "{}", run.all());
    let key = run
        .stdout
        .lines()
        .find_map(|l| l.strip_prefix("key: "))
        .unwrap();
    refusal(api(port, "POST", CONFIRM, ""), 401, "E_KEY_REQUIRED");
    refusal(
        with_token(port, ANSWER, key, &old, DEBUG),
        403,
        "E_CONFIRM_REQUIRED",
    );
    let new = mint(port, key);
    assert_eq!(with_token(port, ANSWER, key, &new, DEBUG).status, 200);
}

#[test]
fn defaults_require_an_expired_choice_and_a_valid_option() {
    let (env, port) = start();
    let open = question("open", NEW);
    let mut never = question("never", OLD);
    never["timeout_secs"] = Value::Null;
    let mut invalid = question("invalid", OLD);
    invalid["recommended_default"] = json!("\u{202e}debug");
    let expired = question("build", OLD);
    write_lines(&env, "questions.jsonl", &[open, never, invalid, expired]);
    let reply = get(port, QUESTIONS);
    let rows = reply["data"]["questions"].as_array().unwrap();
    let find = |id: &str| rows.iter().find(|row| row["id"] == id).unwrap();
    assert_eq!(find("build")["can_accept_default"], true);
    assert_eq!(find("build")["can_answer"], false);
    assert_eq!(find("invalid")["recommended_default"], "debug");
    for id in ["open", "never", "invalid"] {
        assert_eq!(find(id)["can_accept_default"], false);
        refusal(
            post(port, &format!("/api/questions/{id}/accept-default"), ""),
            409,
            "E_DEFAULT_UNAVAILABLE",
        );
    }
    refusal(post(port, ANSWER, DEBUG), 409, "E_QUESTION_EXPIRED");
    refusal(post(port, DEFAULT, "{}"), 400, "E_INVALID_BODY");
    assert!(!source_path(&env, "answers.jsonl").exists());
    let reply = post(port, DEFAULT, "");
    assert_eq!(reply.status, 200, "{}", reply.body);
    let rows = json_lines(&source_path(&env, "answers.jsonl"));
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["answer"], "debug");
    assert_eq!(rows[0]["kind"], "default");
    refusal(post(port, DEFAULT, ""), 409, "E_ALREADY_ANSWERED");
}

#[test]
fn approvals_require_a_terminal_on_both_routes() {
    let (env, port) = start();
    let reply = env.rpc(json!({
        "type": "approval.request", "kind": "repo.publish",
        "subject": "release notes", "purpose": "approve publication"
    }));
    let id = reply["approval"]["id"].as_str().expect("core approval ID");
    let mut row = question(id, OLD);
    row["kind"] = json!("approval");
    row["allow_text"] = json!(true);
    write_lines(&env, "questions.jsonl", &[row]);
    let file = source_path(&env, "answers.jsonl");
    for route in ["answer", "accept-default"] {
        let body = if route == "answer" { DEBUG } else { "" };
        let reply = refusal(
            post(port, &format!("/api/questions/{id}/{route}"), body),
            409,
            "E_APPROVAL_TERMINAL",
        );
        assert_eq!(
            reply["error"],
            "Use oxidepm approvals in a terminal to decide this request."
        );
    }
    assert!(!file.exists());
    let core = env.rpc(json!({"type":"approval.show","id":id}));
    assert_eq!(core["approval"]["state"], "pending", "{core}");

    write_lines(&env, "answers.jsonl", &[answer(id)]);
    let bytes = fs::read(&file).unwrap();
    for (route, body) in [("answer", DEBUG), ("accept-default", "")] {
        refusal(
            post(port, &format!("/api/questions/{id}/{route}"), body),
            409,
            "E_APPROVAL_TERMINAL",
        );
    }
    assert_eq!(fs::read(&file).unwrap(), bytes);
    let reply = get(port, QUESTIONS);
    let row = &reply["data"]["questions"][0];
    assert_eq!(row["answered_by"], "human:web");
    assert_eq!(row["can_answer"], false);
    assert_eq!(row["can_accept_default"], false);
    assert_eq!(
        row["decide_with"],
        format!("oxidepm approvals approve {id}")
    );
}

#[test]
fn unknown_questions_and_invalid_answers_are_refused() {
    let (env, port) = start();
    refusal(post(port, ANSWER, DEBUG), 503, "E_INBOX_UNAVAILABLE");
    let mut rows = vec![question("outside-window", NEW), question("build", NEW)];
    rows.extend((0..199).map(|n| question(&format!("other-{n}"), NEW)));
    write_lines(&env, "questions.jsonl", &rows);
    for path in [
        "/api/questions/unknown/answer",
        "/api/questions/outside-window/answer",
    ] {
        refusal(post(port, path, DEBUG), 404, "E_QUESTION_NOT_FOUND");
    }
    for path in [
        "/api/questions/build%20bad/answer",
        "/api/questions/%FF/answer",
    ] {
        refusal(post(port, path, DEBUG), 400, "E_INVALID_QUESTION_ID");
    }
    for body in [
        r#"{"answer":"custom"}"#,
        r#"{"answer":2}"#,
        "{}",
        r#"{"answer":"  "}"#,
        "{",
    ] {
        refusal(post(port, ANSWER, body), 400, "E_INVALID_ANSWER");
    }
    refusal(
        post(port, ANSWER, &format!("{DEBUG}{}", " ".repeat(8192))),
        413,
        "E_REQUEST_TOO_LARGE",
    );
    assert!(!source_path(&env, "answers.jsonl").exists());
}

#[test]
fn free_text_requires_opt_in_and_respects_limits() {
    let (env, port) = start();
    let mut enabled = question("note", NEW);
    enabled["allow_text"] = json!(true);
    enabled["options"] = json!([]);
    write_lines(&env, "questions.jsonl", &[question("build", NEW), enabled]);
    refusal(
        post(port, ANSWER, r#"{"answer":"custom text"}"#),
        400,
        "E_INVALID_ANSWER",
    );
    let path = "/api/questions/note/answer";
    for value in [" \r\u{202e}\x1b[31m ".to_string(), "é".repeat(501)] {
        refusal(
            post(port, path, &json!({"answer":value}).to_string()),
            400,
            "E_INVALID_ANSWER",
        );
    }
    let reply = get(port, QUESTIONS);
    let row = &reply["data"]["questions"][0];
    assert_eq!(row["id"], "note");
    assert_eq!(row["allow_text"], true);
    assert_eq!(row["can_answer"], true);
    let value = "é".repeat(495);
    let body = json!({"answer": format!(" \x1b[0m{value}")}).to_string();
    assert_eq!(post(port, path, &body).status, 200);
    let rows = json_lines(&source_path(&env, "answers.jsonl"));
    assert_eq!(rows[0]["kind"], "text");
    assert_eq!(rows[0]["answer"], value);
}

#[test]
fn ambiguous_options_are_readable_but_refuse_writes() {
    let (env, port) = start();
    let mut rows = vec![question("duplicate", NEW), question("duplicate", OLD)];
    for (n, options) in [
        json!(["debug", "debug"]),
        json!(["debug", "\u{202e}release"]),
        json!(["debug", "   "]),
        json!(["debug", "x".repeat(121)]),
        json!((0..9).map(|i| i.to_string()).collect::<Vec<_>>()),
    ]
    .into_iter()
    .enumerate()
    {
        let mut row = question(&format!("invalid-{n}"), NEW);
        row["allow_text"] = json!(true);
        row["options"] = options;
        rows.push(row);
    }
    write_lines(&env, "questions.jsonl", &rows);
    let reply = get(port, QUESTIONS);
    let rows = reply["data"]["questions"].as_array().unwrap();
    assert_eq!(rows.len(), 7);
    for row in rows {
        assert_eq!(row["can_answer"], false);
        assert_eq!(row["can_accept_default"], false);
        let id = row["id"].as_str().unwrap();
        let code = if id == "duplicate" {
            "E_QUESTION_AMBIGUOUS"
        } else {
            "E_QUESTION_OPTIONS_INVALID"
        };
        refusal(
            post(port, &format!("/api/questions/{id}/answer"), DEBUG),
            409,
            code,
        );
    }
    refusal(
        post(port, "/api/questions/duplicate/accept-default", ""),
        409,
        "E_QUESTION_AMBIGUOUS",
    );
    assert!(!source_path(&env, "answers.jsonl").exists());
}

#[test]
fn answer_files_use_safe_paths_and_permissions() {
    let (env, port) = start();
    seed(&env);
    let path = source_path(&env, "answers.jsonl");
    let target = source_path(&env, "elsewhere");
    write_source(&env, "elsewhere", "");
    symlink(&target, &path).unwrap();
    refusal(post(port, ANSWER, DEBUG), 503, "E_INBOX_UNAVAILABLE");
    fs::remove_file(&path).unwrap();
    fs::hard_link(&target, &path).unwrap();
    refusal(post(port, ANSWER, DEBUG), 503, "E_INBOX_UNAVAILABLE");
    fs::remove_file(&path).unwrap();
    assert_eq!(fs::metadata(&target).unwrap().len(), 0);

    let dir = path.parent().unwrap();
    fs::set_permissions(dir, fs::Permissions::from_mode(0o770)).unwrap();
    refusal(post(port, ANSWER, DEBUG), 503, "E_INBOX_UNAVAILABLE");
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();

    fs::create_dir(&path).unwrap();
    refusal(post(port, ANSWER, DEBUG), 503, "E_INBOX_UNAVAILABLE");
    fs::remove_dir(&path).unwrap();
    let existing = write_source(&env, "answers.jsonl", "");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o666)).unwrap();
    refusal(post(port, ANSWER, DEBUG), 503, "E_INBOX_UNAVAILABLE");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    flock(&existing, FlockOperation::NonBlockingLockExclusive).unwrap();
    refusal(post(port, ANSWER, DEBUG), 503, "E_INBOX_UNAVAILABLE");
    assert_eq!(existing.metadata().unwrap().len(), 0);
    drop(existing);
    fs::remove_file(&path).unwrap();

    let reply = post(port, ANSWER, DEBUG);
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o7777,
        0o600
    );
}

#[test]
fn full_or_incomplete_answer_logs_refuse_writes() {
    const MAX: u64 = 32 * 1024 * 1024;
    let (env, port) = start();
    seed(&env);
    let path = source_path(&env, "answers.jsonl");
    let pending = answer("other").to_string();
    write_source(&env, "answers.jsonl", &pending);
    refusal(post(port, ANSWER, DEBUG), 503, "E_INBOX_UNAVAILABLE");
    assert_eq!(fs::read_to_string(&path).unwrap(), pending);
    let mut file = File::options().write(true).open(&path).unwrap();
    file.seek(SeekFrom::Start(MAX - 5)).unwrap();
    file.write_all(b"\n").unwrap();
    refusal(post(port, ANSWER, DEBUG), 507, "E_INBOX_FULL");
    assert_eq!(file.metadata().unwrap().len(), MAX - 4);
    file.set_len(MAX + 1).unwrap();
    refusal(post(port, ANSWER, DEBUG), 507, "E_INBOX_FULL");
    assert_eq!(file.metadata().unwrap().len(), MAX + 1);
}

#[test]
fn the_question_log_is_unchanged() {
    let (env, port) = start();
    seed(&env);
    let path = source_path(&env, "questions.jsonl");
    let before = fs::read(&path).unwrap();
    let modified = fs::metadata(&path).unwrap().modified().unwrap();
    assert_eq!(post(port, ANSWER, DEBUG).status, 200);
    assert_eq!(fs::read(&path).unwrap(), before);
    assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), modified);
}

#[test]
fn audit_covers_guard_and_handler_refusals_without_request_data() {
    let (env, port) = start();
    seed(&env);
    let addr = format!("127.0.0.1:{port}");
    let path = "/api/questions/private-route-value/answer";
    refusal(
        request_with(
            &addr,
            "POST",
            path,
            Some("private-host.invalid"),
            &[("X-API-Key", KEY)],
            "",
        )
        .unwrap(),
        403,
        "E_HOST_REFUSED",
    );
    refusal(
        api_with(
            port,
            "POST",
            path,
            &[
                ("X-API-Key", KEY),
                ("Origin", "http://private-origin.invalid"),
            ],
            "",
        ),
        403,
        "E_ORIGIN_REFUSED",
    );
    refusal(
        api_with(
            port,
            "POST",
            path,
            &[("X-API-Key", "private-key-value")],
            "",
        ),
        401,
        "E_KEY_REQUIRED",
    );
    refusal(api(port, "POST", path, ""), 403, "E_CONFIRM_REQUIRED");
    let token = mint(port, KEY);
    refusal(
        with_token(port, path, KEY, &token, "private-body-value"),
        400,
        "E_INVALID_ANSWER",
    );
    refusal(post(port, path, DEBUG), 404, "E_QUESTION_NOT_FOUND");
    let events = audit(&env);
    for code in [
        "E_HOST_REFUSED",
        "E_ORIGIN_REFUSED",
        "E_KEY_REQUIRED",
        "E_CONFIRM_REQUIRED",
        "E_INVALID_ANSWER",
        "E_QUESTION_NOT_FOUND",
    ] {
        assert_event(&events, "answer", "refused", code);
    }
    for event in &events {
        assert_eq!(event.as_object().unwrap().len(), 4);
        event["at"]
            .as_str()
            .unwrap()
            .parse::<DateTime<Utc>>()
            .unwrap();
    }
    let file = env.state_dir().join("audit.jsonl");
    assert_eq!(
        fs::metadata(&file).unwrap().permissions().mode() & 0o7777,
        0o600
    );
    let audit_log = fs::read_to_string(file).unwrap();
    for value in [
        KEY,
        &token,
        "private-host",
        "private-origin",
        "private-key-value",
        "private-route-value",
        "private-body-value",
    ] {
        assert!(!audit_log.contains(value));
    }
    let count = events.len();
    assert_eq!(api_with(port, "POST", "/api/unknown", &[], "").status, 401);
    assert_eq!(audit(&env).len(), count);
}

#[test]
fn an_unavailable_audit_prevents_an_answer() {
    let (env, port) = start();
    seed(&env);
    let token = mint(port, KEY);
    let path = env.state_dir().join("audit.jsonl");
    let target = env.state_dir().join("other.log");
    fs::rename(&path, &target).unwrap();
    let before = fs::read(&target).unwrap();
    symlink(&target, &path).unwrap();
    refusal(
        with_token(port, ANSWER, KEY, &token, DEBUG),
        503,
        "E_AUDIT_UNAVAILABLE",
    );
    assert!(!source_path(&env, "answers.jsonl").exists());
    assert_eq!(fs::read(&target).unwrap(), before);
    fs::remove_file(&path).unwrap();
    fs::rename(&target, &path).unwrap();
    let token = mint(port, KEY);
    let mut audit = File::options().append(true).open(&path).unwrap();
    audit.write_all(b"{").unwrap();
    refusal(
        with_token(port, ANSWER, KEY, &token, DEBUG),
        503,
        "E_AUDIT_UNAVAILABLE",
    );
    assert!(!source_path(&env, "answers.jsonl").exists());
    assert!(wait_for(10, || env
        .adapter_stderr()
        .contains("could not record inbox audit")));
}

#[test]
fn audit_rotates_at_its_size_limit() {
    const MAX: u64 = 1024 * 1024;
    let (env, port) = start();
    mint(port, KEY);
    let path = env.state_dir().join("audit.jsonl");
    let previous = env.state_dir().join("audit.jsonl.1");
    let mut file = File::options().write(true).open(&path).unwrap();
    file.seek(SeekFrom::Start(MAX - 1)).unwrap();
    file.write_all(b"\n").unwrap();
    drop(file);
    refusal(api(port, "POST", ANSWER, DEBUG), 403, "E_CONFIRM_REQUIRED");
    assert_eq!(fs::metadata(&previous).unwrap().len(), MAX);
    assert_eq!(
        fs::metadata(&previous).unwrap().permissions().mode() & 0o7777,
        0o600
    );
    assert_event(&audit(&env), "answer", "refused", "E_CONFIRM_REQUIRED");
}
