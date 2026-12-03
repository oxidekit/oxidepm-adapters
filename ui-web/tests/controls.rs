//! Confirmed lifecycle controls through the sandboxed web adapter.

mod support;

use std::fs;
use std::path::Path;

use oxidepm_core::{AppSpec, Runtime};
use serde_json::{json, Value};
use support::*;

const STOP: &str = "/api/controls/stop-tree";
const REQUEUE: &str = "/api/controls/requeue";

fn start() -> (Env, u16) {
    support::inbox::start_web("controls = true\n")
}

fn status(env: &Env, name: &str) -> Value {
    let reply = env.rpc(json!({"type": "status_snapshot"}));
    reply["apps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == name)
        .unwrap()
        .clone()
}

fn start_app(env: &Env, name: &str, opted_in: bool) -> (u32, u32) {
    let reply = env.start_app_with(name, "exec sleep 300", false, &["fixture"], opted_in);
    assert_eq!(reply["type"], "started", "{reply}");
    let pid = env.wait_running(name);
    let id = u32::try_from(status(env, name)["id"].as_u64().unwrap()).unwrap();
    (id, pid)
}

fn mint(port: u16) -> String {
    let reply = api(port, "POST", "/api/confirm", "");
    assert_eq!(reply.status, 200, "{}", reply.body);
    reply.json()["confirm"].as_str().unwrap().to_string()
}

fn body(app: u32, dry_run: bool) -> String {
    json!({"app": app, "dry_run": dry_run}).to_string()
}

fn plan(port: u16, route: &str, app: u32) -> Value {
    success(api(port, "POST", route, &body(app, true)))
}

fn run(port: u16, route: &str, app: u32, token: &str) -> Http {
    api_with(
        port,
        "POST",
        route,
        &[("X-API-Key", KEY), ("X-OXD-Confirm", token)],
        &body(app, false),
    )
}

fn success(reply: Http) -> Value {
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert_eq!(reply.header("cache-control"), Some("no-store"));
    let value = reply.json();
    assert_eq!(value["success"], true, "{value}");
    value["data"].clone()
}

fn refusal(reply: Http, status: u16, code: &str) -> Value {
    assert_eq!(reply.status, status, "{}", reply.body);
    assert_eq!(reply.header("cache-control"), Some("no-store"));
    let value = reply.json();
    assert_eq!(value["success"], false, "{value}");
    assert_eq!(value["code"], code, "{value}");
    value
}

fn audit_lines(path: &Path) -> Vec<Value> {
    fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

fn assert_audit(env: &Env, action: &str, app: Option<u32>, outcome: &str, reason: &str) {
    let path = env.state_dir().join("audit.jsonl");
    // The local response waits for the audit append.
    let events: Vec<Value> = fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert!(
        events.iter().any(|event| {
            event["action"] == action
                && event["app"] == json!(app)
                && event["outcome"] == outcome
                && event["reason"] == reason
        }),
        "missing {action}/{app:?}/{outcome}/{reason} in {events:?}"
    );
}

#[test]
fn control_routes_are_404_when_controls_are_off() {
    let (_env, port) = support::inbox::start_web("");
    for route in [STOP, REQUEUE] {
        for dry_run in [true, false] {
            let reply = api(port, "POST", route, &body(1, dry_run));
            assert_eq!(reply.status, 404, "{}", reply.body);
            assert_eq!(reply.json()["error"], "not found");
        }
    }
}

#[test]
fn a_dry_run_changes_nothing_and_needs_no_token() {
    let (env, port) = start();
    let (id, pid) = start_app(&env, "worker", true);
    assert!(wait_for(10, || status(&env, "worker")["tree"]
        ["process_count"]
        == 1));
    for (route, op) in [(STOP, "stop"), (REQUEUE, "restart")] {
        let response = plan(port, route, id);
        assert_eq!(response["type"], "dry_run", "{response}");
        assert_eq!(response["plan"]["op"], op);
        assert_eq!(response["plan"]["decision"]["decision"], "allow");
        assert_eq!(response["plan"]["items"][0]["id"], id);
        assert_eq!(response["name"], "worker");
        assert_eq!(response["process_count"], 1);
        assert_eq!(status(&env, "worker")["pid"], pid);
    }
}

#[test]
fn a_real_run_without_a_plan_is_409() {
    let (env, port) = start();
    let (id, pid) = start_app(&env, "worker", true);
    let (other, _) = start_app(&env, "other", true);
    plan(port, STOP, other);
    plan(port, REQUEUE, id);
    let token = mint(port);
    let denied = refusal(run(port, STOP, id, &token), 409, "E_PLAN_REQUIRED");
    assert_eq!(denied["error"], "run the plan first");
    assert_eq!(status(&env, "worker")["pid"], pid);
    plan(port, STOP, id);
    success(run(port, STOP, id, &token));
}

#[test]
fn a_real_run_without_a_token_is_403_and_audited() {
    let (env, port) = start();
    let (id, pid) = start_app(&env, "worker", true);
    plan(port, STOP, id);
    refusal(
        api(port, "POST", STOP, &body(id, false)),
        403,
        "E_CONFIRM_REQUIRED",
    );
    assert_eq!(status(&env, "worker")["pid"], pid);
    assert_audit(&env, "stop-tree", Some(id), "refused", "E_CONFIRM_REQUIRED");
    success(run(port, STOP, id, &mint(port)));
}

#[test]
fn a_token_is_consumed_by_the_run() {
    let (env, port) = start();
    let (id, _) = start_app(&env, "worker", true);
    let token = mint(port);
    plan(port, STOP, id);
    success(run(port, STOP, id, &token));
    plan(port, REQUEUE, id);
    refusal(run(port, REQUEUE, id, &token), 403, "E_CONFIRM_REQUIRED");
    assert_eq!(status(&env, "worker")["state"], "stopped");
}

#[test]
fn an_ai_actor_header_is_refused() {
    let (env, port) = start();
    let (id, pid) = start_app(&env, "worker", true);
    plan(port, STOP, id);
    let token = mint(port);
    for dry_run in [true, false] {
        refusal(
            api_with(
                port,
                "POST",
                STOP,
                &[
                    ("X-API-Key", KEY),
                    ("X-OXD-Confirm", &token),
                    ("X-OXD-Actor", "ai:fixture"),
                ],
                &body(id, dry_run),
            ),
            403,
            "E_ACTOR_REFUSED",
        );
    }
    assert_eq!(status(&env, "worker")["pid"], pid);
    assert_audit(&env, "stop-tree", Some(id), "refused", "E_ACTOR_REFUSED");
    success(run(port, STOP, id, &token));
}

#[test]
fn a_name_or_tag_in_app_is_400() {
    let (_env, port) = start();
    for app in [
        json!("worker"),
        json!("@fixture"),
        json!("1"),
        json!(-1),
        json!(1.5),
    ] {
        refusal(
            api(
                port,
                "POST",
                STOP,
                &json!({"app": app, "dry_run": true}).to_string(),
            ),
            400,
            "E_INVALID_BODY",
        );
    }
}

#[test]
fn an_unknown_id_is_404() {
    let (env, port) = start();
    refusal(
        api(port, "POST", REQUEUE, &body(999, true)),
        404,
        "E_APP_NOT_FOUND",
    );
    assert_audit(&env, "requeue", Some(999), "refused", "E_APP_NOT_FOUND");
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Process {
    pid: u32,
    pgid: u32,
    started: u64,
}

fn process(pid: u32) -> Option<Process> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (_, fields) = stat.rsplit_once(')')?;
    let fields: Vec<_> = fields.split_whitespace().collect();
    if fields.first() == Some(&"Z") {
        return None;
    }
    Some(Process {
        pid,
        pgid: fields.get(2)?.parse().ok()?,
        started: fields.get(19)?.parse().ok()?,
    })
}

fn child_from(env: &Env, file: &str) -> Process {
    let path = env.project().join(file);
    let mut child = None;
    assert!(
        wait_for(10, || {
            child = fs::read_to_string(&path)
                .ok()
                .and_then(|pid| pid.trim().parse().ok())
                .and_then(process);
            child.is_some()
        }),
        "child did not start: {}",
        path.display()
    );
    child.unwrap()
}

fn start_tree(env: &Env, name: &str) -> (u32, [Process; 3]) {
    let group_file = format!("{name}.group.pid");
    let detached_file = format!("{name}.detached.pid");
    let script = format!(
        "sleep 300 </dev/null >/dev/null 2>&1 & echo $! > {group_file}; \
         setsid sh -c 'echo $$ > {detached_file}; exec sleep 300' </dev/null >/dev/null 2>&1 & wait"
    );
    let mut spec = AppSpec::new(name.into(), Runtime::CMD, "sh".into(), env.project());
    spec.args = vec!["-c".into(), script];
    spec.adapters.insert(ADAPTER.into(), json!({}));
    spec.restart_policy.auto_restart = false;
    spec.reap_on_exit = true;
    let reply = env.rpc(json!({"type": "start", "spec": spec}));
    assert_eq!(reply["type"], "started", "{reply}");
    let leader = process(env.wait_running(name)).unwrap();
    let member = child_from(env, &group_file);
    let detached = child_from(env, &detached_file);
    assert_eq!(leader.pgid, leader.pid);
    assert_eq!(member.pgid, leader.pgid);
    assert_ne!(detached.pgid, leader.pgid);
    assert!(wait_for(10, || status(env, name)["tree"]["process_count"]
        .as_u64()
        .is_some_and(|count| count >= 3)));
    let id = u32::try_from(status(env, name)["id"].as_u64().unwrap()).unwrap();
    (id, [leader, member, detached])
}

#[test]
fn stop_tree_ends_exactly_the_process_group_of_one_lane() {
    let (env, port) = start();
    let (id, stopping) = start_tree(&env, "first");
    let (_, staying) = start_tree(&env, "second");
    assert_ne!(stopping[0].pgid, staying[0].pgid);
    plan(port, STOP, id);
    let response = success(run(port, STOP, id, &mint(port)));
    assert_eq!(response["type"], "stopped", "{response}");
    assert_eq!(response["count"], 1);
    assert_eq!(response["items"][0]["id"], id);
    assert!(wait_for(10, || stopping
        .iter()
        .all(|p| process(p.pid) != Some(*p))));
    assert_eq!(status(&env, "first")["state"], "stopped");
    assert_eq!(status(&env, "second")["pid"], staying[0].pid);
    for p in staying {
        assert_eq!(process(p.pid), Some(p));
    }
}

#[test]
fn requeue_restarts_the_app_by_id() {
    let (env, port) = start();
    let (id, pid) = start_app(&env, "worker", true);
    plan(port, REQUEUE, id);
    let response = success(run(port, REQUEUE, id, &mint(port)));
    assert_eq!(response["type"], "restarted", "{response}");
    assert_eq!(response["count"], 1);
    assert_eq!(response["items"][0]["id"], id);
    assert!(wait_for(10, || status(&env, "worker")["pid"]
        .as_u64()
        .is_some_and(|new| new != u64::from(pid))));
}

#[test]
fn an_app_that_does_not_list_the_adapter_is_refused_by_the_daemon_and_the_refusal_is_shown() {
    let (env, port) = start();
    let (id, pid) = start_app(&env, "outside", false);
    let reply = refusal(
        api(port, "POST", STOP, &body(id, true)),
        403,
        "E_POLICY_DENIED",
    );
    assert!(reply["error"].as_str().unwrap().contains("opted-in"));
    assert_eq!(reply["data"]["type"], "dry_run");
    assert_eq!(reply["data"]["plan"]["decision"]["code"], "E_POLICY_DENIED");
    refusal(run(port, STOP, id, &mint(port)), 409, "E_PLAN_REQUIRED");
    assert_eq!(status(&env, "outside")["pid"], pid);
    assert_audit(&env, "stop-tree", Some(id), "refused", "E_POLICY_DENIED");
}

#[test]
fn a_real_run_shows_a_daemon_refusal_after_planning() {
    let (env, port) = start();
    let (id, pid) = start_app(&env, "worker", true);
    plan(port, STOP, id);
    let reply = env.rpc(json!({
        "type": "set_policy",
        "selector": {"by": "id", "value": id},
        "protected": true,
    }));
    assert_ne!(reply["type"], "error", "{reply}");
    refusal(run(port, STOP, id, &mint(port)), 403, "E_PROTECTED");
    assert_eq!(status(&env, "worker")["pid"], pid);
    assert_audit(&env, "stop-tree", Some(id), "refused", "E_PROTECTED");
    refusal(run(port, STOP, id, &mint(port)), 409, "E_PLAN_REQUIRED");
}

#[test]
fn a_second_real_call_needs_a_new_plan() {
    let (env, port) = start();
    let (id, _) = start_app(&env, "worker", true);
    plan(port, STOP, id);
    success(run(port, STOP, id, &mint(port)));
    refusal(run(port, STOP, id, &mint(port)), 409, "E_PLAN_REQUIRED");
}

#[test]
fn concurrent_runs_can_use_a_plan_only_once() {
    let (env, port) = start();
    let (id, _) = start_app(&env, "worker", true);
    plan(port, STOP, id);
    let first = mint(port);
    let second = mint(port);
    let mut responses = std::thread::scope(|scope| {
        let first = scope.spawn(|| run(port, STOP, id, &first));
        let second = scope.spawn(|| run(port, STOP, id, &second));
        [first.join().unwrap(), second.join().unwrap()]
    });
    responses.sort_by_key(|reply| reply.status);
    let [allowed, denied] = responses;
    assert_eq!(success(allowed)["count"], 1);
    refusal(denied, 409, "E_PLAN_REQUIRED");
}

#[test]
fn a_run_needs_a_writable_audit() {
    let (env, port) = start();
    let (id, pid) = start_app(&env, "worker", true);
    plan(port, STOP, id);
    let token = mint(port);
    let audit = env.state_dir().join("audit.jsonl");
    fs::write(audit, "incomplete").unwrap();
    refusal(run(port, STOP, id, &token), 503, "E_AUDIT_UNAVAILABLE");
    assert_eq!(status(&env, "worker")["pid"], pid);
}

#[test]
fn a_foreign_origin_post_is_refused() {
    let (env, port) = start();
    refusal(
        api_with(
            port,
            "POST",
            STOP,
            &[("X-API-Key", KEY), ("Origin", "http://foreign.invalid")],
            &body(1, false),
        ),
        403,
        "E_ORIGIN_REFUSED",
    );
    assert_audit(&env, "stop-tree", None, "refused", "E_ORIGIN_REFUSED");
}

#[test]
fn the_routes_need_key_and_host() {
    let (env, port) = start();
    let addr = format!("127.0.0.1:{port}");
    for (route, action) in [(STOP, "stop-tree"), (REQUEUE, "requeue")] {
        refusal(
            api_with(port, "POST", route, &[], &body(1, false)),
            401,
            "E_KEY_REQUIRED",
        );
        refusal(
            request_with(
                &addr,
                "POST",
                route,
                Some("unlisted.invalid"),
                &[("X-API-Key", KEY)],
                &body(1, true),
            )
            .unwrap(),
            403,
            "E_HOST_REFUSED",
        );
        assert_audit(&env, action, None, "refused", "E_KEY_REQUIRED");
        assert_audit(&env, action, None, "refused", "E_HOST_REFUSED");
    }
}

#[test]
fn audit_lines_exist_for_plan_allowed_and_denied() {
    let (env, port) = start();
    let (id, _) = start_app(&env, "worker", true);
    plan(port, STOP, id);
    let daemon = env.home.join("audit/audit.jsonl");
    assert!(
        wait_for(10, || audit_lines(&daemon).iter().any(|line| {
            line["phase"] == "note"
                && line["adapter"]["name"] == ADAPTER
                && line["text"] == "Adapter reported a note"
        })),
        "the plan's audit note did not reach the daemon"
    );
    refusal(
        api(port, "POST", STOP, &body(id, false)),
        403,
        "E_CONFIRM_REQUIRED",
    );
    success(run(port, STOP, id, &mint(port)));
    assert_audit(&env, "stop-tree", Some(id), "planned", "OK");
    assert_audit(&env, "stop-tree", Some(id), "authorized", "OK");
    assert_audit(&env, "stop-tree", Some(id), "succeeded", "OK");
    assert_audit(&env, "stop-tree", Some(id), "refused", "E_CONFIRM_REQUIRED");
    assert!(wait_for(10, || {
        let lines = audit_lines(&daemon);
        [true, false].iter().all(|dry_run| {
            lines.iter().any(|line| {
                line["op"] == "stop"
                    && line["phase"] == "decision"
                    && line["end_user"] == "web"
                    && line["dry_run"].as_bool().unwrap_or(false) == *dry_run
            })
        })
    }));
}
