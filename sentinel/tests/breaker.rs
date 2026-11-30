use std::fs;

use chrono::{DateTime, Utc};
use oxidepm_core::{AppSpec, Runtime};
use oxidepm_runtime_testkit::{wait_for, Env};
use serde_json::{json, Value};

mod support;

use support::{enable, install, result};

const BREAKER: &str = "
[login_breaker]
apps = ['login-worker', 'other-worker']
count = 3
window_minutes = 1
hold_secs = 120
";

const OBSERVE: &str = "
debounce_ms = 0
[[log_rules]]
name = 'first-lines'
literal = 'Waiting for authentication'
apps = ['login-worker', 'other-worker']
count = 2
window_secs = 60
action = 'flag'

[[log_rules]]
name = 'last-line'
literal = 'Open this URL'
apps = ['login-worker', 'other-worker']
count = 1
window_secs = 60
action = 'flag'
";

const LOGIN_LOOP: &str = r#"
sleep 120 &
child=$!
printf '%s\n' "$child" > "$1.child"
printf '%s\n' 'Waiting for authentication' 'Waiting for authentication'
while [ ! -f "$1.more" ]; do sleep 0.05; done
printf '%s\n' 'Open this URL: https://example.invalid/?token=synthetic-login-value'
wait "$child"
"#;

struct App {
    id: u32,
    pid: u32,
    child: u32,
}

fn start(env: &Env, name: &str) -> App {
    let mut spec = AppSpec::new(name.into(), Runtime::CMD, "/bin/sh".into(), env.project());
    spec.args = vec![
        "-c".into(),
        LOGIN_LOOP.into(),
        "fixture".into(),
        name.into(),
    ];
    spec.adapters
        .insert("sentinel".into(), json!({"log_stream": true}));
    let started = env.rpc(json!({"type": "start", "spec": spec}));
    assert_eq!(started["type"], "started", "{started}");
    let pid = env.wait_running(name);
    let child_file = env.project().join(format!("{name}.child"));
    let mut child = None;
    assert!(wait_for(5, || {
        child = fs::read_to_string(&child_file)
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok());
        child.is_some()
    }));
    let (child_state, group) = process(child.unwrap()).unwrap();
    assert_ne!(child_state, "Z");
    assert_eq!(group, pid);
    App {
        id: started["id"].as_u64().unwrap() as u32,
        pid,
        child: child.unwrap(),
    }
}

fn process(pid: u32) -> Option<(String, u32)> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let mut fields = stat.rsplit_once(") ")?.1.split_ascii_whitespace();
    let state = fields.next()?.to_owned();
    let group = fields.nth(1)?.parse().ok()?;
    Some((state, group))
}

fn item(env: &Env, kind: &str, app: u32) -> Option<Value> {
    result(env, &["items"])?
        .as_array()?
        .iter()
        .find(|item| item["kind"] == kind && item["subject"] == app)
        .cloned()
}

fn snapshot(env: &Env, app: u32) -> Value {
    let status = env.rpc(json!({"type": "status_snapshot"}));
    status["apps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == app)
        .unwrap_or_else(|| panic!("missing app {app}: {status}"))
        .clone()
}

fn release_last_line(env: &Env, name: &str) {
    fs::write(env.project().join(format!("{name}.more")), "").unwrap();
}

fn running_without_hold(env: &Env, app: &App) {
    let row = snapshot(env, app.id);
    assert_eq!(row["state"], "running", "{row}");
    assert_eq!(row["pid"], app.pid, "{row}");
    assert!(row["hold_reason"].is_null(), "{row}");
    assert!(row["hold_until"].is_null(), "{row}");
    assert!(process(app.child).is_some_and(|(state, group)| state != "Z" && group == app.pid));
}

#[test]
fn breaker_holds_and_stops_only_the_app_that_reaches_the_threshold() {
    let (env, fingerprint) = install(&format!("{OBSERVE}{BREAKER}"));
    if !enable(&env, &fingerprint, &[]) {
        return;
    }
    let other = start(&env, "other-worker");
    let app = start(&env, "login-worker");
    for app in [&app, &other] {
        assert!(wait_for(10, || item(
            &env,
            "log_pattern:first-lines",
            app.id
        )
        .is_some()));
        assert!(item(&env, "login_breaker", app.id).is_none());
        running_without_hold(&env, app);
    }

    let started = Utc::now();
    release_last_line(&env, "login-worker");
    assert!(
        wait_for(10, || item(&env, "login_breaker", app.id)
            .and_then(|item| item["detail"].as_str().map(str::to_owned))
            .is_some_and(|detail| detail.contains("app stopped"))),
        "{}",
        env.cli_raw(&["sentinel", "items"]).all()
    );
    let item = item(&env, "login_breaker", app.id).unwrap();
    assert_eq!(item["label"], "login-worker");
    assert_eq!(item["value"], 3);
    assert_eq!(item["severity"], "critical");
    let ids = item["evidence_ids"].as_array().unwrap();
    let listing = env.cli_raw(&["sentinel", "items"]);
    assert_eq!(ids.len(), 3);
    for (index, id) in ids.iter().enumerate() {
        let id = id.as_str().unwrap();
        assert!(
            id.starts_with(&format!("log:{}:{}:", app.id, index + 1)),
            "{id}"
        );
        assert!(listing.stdout.contains(id), "{}", listing.all());
    }
    assert!(!listing.all().contains("synthetic-login-value"));

    let held = snapshot(&env, app.id);
    assert_eq!(held["state"], "stopped", "{held}");
    assert_eq!(
        held["hold_reason"], "Sentinel login circuit breaker",
        "{held}"
    );
    let expires = held["hold_until"].as_str().unwrap();
    assert!(item["detail"].as_str().unwrap().contains(expires));
    let expires = DateTime::parse_from_rfc3339(expires).unwrap().to_utc();
    assert!(
        expires >= started + chrono::TimeDelta::seconds(120),
        "{held}"
    );
    assert!(
        expires <= Utc::now() + chrono::TimeDelta::seconds(120),
        "{held}"
    );
    assert!(wait_for(5, || process(app.child)
        .is_none_or(|(state, _)| state == "Z")));
    running_without_hold(&env, &other);
}

#[test]
fn login_text_does_not_stop_an_app_when_the_breaker_is_unconfigured() {
    let (env, fingerprint) = install(OBSERVE);
    if !enable(&env, &fingerprint, &[]) {
        return;
    }
    let app = start(&env, "login-worker");
    release_last_line(&env, "login-worker");
    assert!(wait_for(10, || item(&env, "log_pattern:last-line", app.id).is_some()));
    assert!(item(&env, "login_breaker", app.id).is_none());
    running_without_hold(&env, &app);
}

#[test]
fn breaker_refuses_without_the_lifecycle_grant() {
    let (env, fingerprint) = install(&format!("{OBSERVE}{BREAKER}"));
    if !enable(&env, &fingerprint, &["--level", "read"]) {
        return;
    }
    let app = start(&env, "login-worker");
    release_last_line(&env, "login-worker");
    assert!(
        wait_for(10, || item(&env, "login_breaker", app.id).is_some()),
        "{}",
        env.cli_raw(&["sentinel", "items"]).all()
    );
    let item = item(&env, "login_breaker", app.id).unwrap();
    assert_eq!(
        item["detail"],
        "Login circuit breaker requires the lifecycle host grant"
    );
    assert_eq!(item["evidence_ids"].as_array().unwrap().len(), 3);
    running_without_hold(&env, &app);
}

#[test]
fn breaker_leaves_a_running_app_alone_when_its_hold_is_refused() {
    let (env, fingerprint) = install(&format!("{OBSERVE}{BREAKER}"));
    if !enable(&env, &fingerprint, &[]) {
        return;
    }
    let app = start(&env, "login-worker");
    let held = env.rpc(json!({
        "type":"set_hold", "app":{"by":"id","value":app.id}, "reason":"Operator maintenance",
    }));
    assert_eq!(held["type"], "ok", "{held}");
    release_last_line(&env, "login-worker");
    assert!(
        wait_for(10, || item(&env, "login_breaker", app.id).is_some_and(
            |item| item["detail"] == "Daemon refused the app hold"
        )),
        "{}",
        env.cli_raw(&["sentinel", "items"]).all()
    );
    let row = snapshot(&env, app.id);
    assert_eq!(row["state"], "running", "{row}");
    assert_eq!(row["pid"], app.pid, "{row}");
    assert_eq!(row["hold_reason"], "Operator maintenance", "{row}");
}
