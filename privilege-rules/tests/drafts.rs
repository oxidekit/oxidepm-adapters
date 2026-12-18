use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use oxidepm_adapter_kit::{scrub::digest_hex, state::StateDir};
use oxidepm_adapter_privilege_rules::DraftService;
use oxidepm_adapter_proto::messages::{ActorView, InvokeParams, InvokeResult};
use oxidepm_time::{SignedDuration, Timestamp};
use serde_json::{json, Value};

const CONFIG: &str = "commands.json";
const STORE: &str = "rules.json";
const DRAFT: &str = "generated/50-oxidepm-operator";
const EXPIRY: &str = "2030-01-02T00:00:00Z";

fn now() -> Timestamp {
    "2030-01-01T00:00:00Z".parse().unwrap()
}

fn entry(id: &str, program: &str, args: &[&str], run_as: &str) -> Value {
    json!({"id": id, "program": program, "args": args, "run_as": run_as})
}

fn ordinary_entries() -> Vec<Value> {
    vec![
        entry(
            "REPORT",
            "/opt/fixture/report",
            &["status", "daily"],
            "service_user",
        ),
        entry("EMPTY", "/opt/fixture/idle", &[], "root"),
    ]
}

fn config(state: &Path, grantee: &str, commands: Vec<Value>) {
    StateDir::open(state)
        .unwrap()
        .write_private(
            CONFIG,
            &serde_json::to_vec(&json!({"grantee":grantee,"commands":commands})).unwrap(),
        )
        .unwrap();
}

fn call(args: &[&str], class: &str, dry_run: bool) -> InvokeParams {
    InvokeParams {
        verb: "privilege-rules".into(),
        argv: args.iter().map(|arg| (*arg).into()).collect(),
        cwd: "/".into(),
        dry_run,
        actor: ActorView {
            class: class.into(),
            label: "fixture".into(),
        },
        tty: false,
    }
}

fn handle(service: &DraftService, call: &InvokeParams, time: Timestamp) -> InvokeResult {
    tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(service.handle(call, time))
}

fn run(service: &DraftService, args: &[&str], time: Timestamp) -> InvokeResult {
    handle(service, &call(args, "human", false), time)
}

fn add_args<'a>(id: &'a str, expiry: &'a str) -> [&'a str; 8] {
    [
        "add",
        id,
        "--tag",
        "daily",
        "--reason",
        "Sample report",
        "--expires",
        expiry,
    ]
}

fn success(result: InvokeResult) -> Value {
    assert_eq!(result.exit_code, 0, "{:?}", result.result);
    result.result.unwrap()
}

fn refusal(result: InvokeResult, code: &str) {
    assert_ne!(result.exit_code, 0);
    assert_eq!(result.result.unwrap()["code"], code);
}

#[test]
fn exact_entries_render_a_sorted_unvalidated_golden_draft() {
    let temp = tempfile::tempdir().unwrap();
    let state = temp.path().join("state");
    config(&state, "operator", ordinary_entries());
    let service = DraftService::new(state.clone());
    for id in ["REPORT", "EMPTY"] {
        assert_eq!(
            success(run(&service, &add_args(id, EXPIRY), now()))["id"],
            id
        );
    }
    let first = success(run(&service, &["generate"], now()));
    let bytes = fs::read(state.join(DRAFT)).unwrap();
    assert_eq!(bytes, include_bytes!("fixtures/private-draft.txt"));
    assert_eq!(first["sha256"], digest_hex(&bytes));
    assert_eq!(first["validation"], "unvalidated");
    assert_eq!(
        fs::metadata(state.join(DRAFT))
            .unwrap()
            .permissions()
            .mode()
            & 0o7777,
        0o600
    );
    assert_eq!(
        fs::metadata(state.join(STORE))
            .unwrap()
            .permissions()
            .mode()
            & 0o7777,
        0o600
    );
    assert_eq!(
        first,
        success(run(
            &service,
            &["generate"],
            now() + SignedDuration::from_secs(1)
        ))
    );
    assert_eq!(bytes, fs::read(state.join(DRAFT)).unwrap());

    let list = success(run(&service, &["list"], now()));
    assert_eq!(list["rules"][0]["id"], "EMPTY");
    assert_eq!(list["rules"][1]["id"], "REPORT");
    let explain = success(run(&service, &["explain", "REPORT"], now()));
    assert_eq!(explain["args"], json!(["status", "daily"]));
    assert_eq!(explain["run_as"], "service_user");
    assert_eq!(explain["validation"], "unvalidated");
    success(run(&service, &["remove", "REPORT"], now()));
    assert_eq!(
        success(run(&service, &["list"], now()))["rules"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 1);
}

#[test]
fn invalid_ambiguous_and_unknown_commands_fail_closed() {
    let temp = tempfile::tempdir().unwrap();
    let state = temp.path();
    let service = DraftService::new(state.into());
    let good = entry("REPORT", "/opt/fixture/report", &[], "root");
    for bad in [
        entry("all", "/opt/fixture/report", &[], "root"),
        entry("REPORT", "/opt/fixture/report", &[], "ALL"),
        entry("REPORT", "/opt/fixture/report", &[], "%wheel"),
        entry("REPORT", "/opt/fixture/report", &[], "#0"),
        entry("REPORT", "report", &[], "root"),
        entry("REPORT", "/opt/../fixture/report", &[], "root"),
        entry("REPORT", "/opt/fixture/", &[], "root"),
        entry("REPORT", "/opt//fixture/report", &[], "root"),
        entry("REPORT", "/opt/fixture/re*port", &[], "root"),
        entry("REPORT", "/opt/fixture/REPORT", &[""], "root"),
    ] {
        config(state, "operator", vec![bad]);
        refusal(
            run(&service, &add_args("REPORT", EXPIRY), now()),
            "invalid_config",
        );
    }
    for arg in [
        "two words",
        "*",
        "!sample",
        "a:b",
        "a,b",
        "a=b",
        "a\\b",
        "a\nb",
        "a\tb",
        "\"sample\"",
    ] {
        config(
            state,
            "operator",
            vec![entry("REPORT", "/opt/fixture/report", &[arg], "root")],
        );
        refusal(
            run(&service, &add_args("REPORT", EXPIRY), now()),
            "invalid_config",
        );
    }
    for grantee in ["ALL", "%operators", "#0", "operator:root", " operator"] {
        config(state, grantee, vec![good.clone()]);
        refusal(
            run(&service, &add_args("REPORT", EXPIRY), now()),
            "invalid_config",
        );
    }
    for other in [
        good.clone(),
        entry("REPORT", "/opt/fixture/other", &[], "root"),
        entry("OTHER", "/opt/fixture/report", &[], "root"),
    ] {
        config(state, "operator", vec![good.clone(), other]);
        refusal(
            run(&service, &add_args("REPORT", EXPIRY), now()),
            "invalid_config",
        );
    }
    config(state, "operator", vec![good]);
    refusal(
        run(&service, &add_args("MISSING", EXPIRY), now()),
        "unknown_entry",
    );
    assert!(!state.join(STORE).exists());
}

#[test]
fn expiry_and_configuration_changes_do_not_generate_active_rules() {
    let temp = tempfile::tempdir().unwrap();
    let state = temp.path();
    config(state, "operator", ordinary_entries());
    let service = DraftService::new(state.into());

    for expiry in [
        "2029-12-31T23:59:59Z",
        "2030-01-01T00:00:00Z",
        "2030-01-31T00:00:01Z",
    ] {
        refusal(
            run(&service, &add_args("REPORT", expiry), now()),
            "invalid_expiry",
        );
    }
    success(run(&service, &add_args("REPORT", EXPIRY), now()));
    config(
        state,
        "operator",
        vec![entry("REPORT", "/opt/fixture/other", &[], "root")],
    );
    refusal(run(&service, &["generate"], now()), "changed_entry");
    assert!(!state.join(DRAFT).exists());
    let expired = "2030-01-02T00:00:00Z".parse().unwrap();
    assert_eq!(success(run(&service, &["generate"], expired))["rules"], 0);
    assert!(!fs::read_to_string(state.join(DRAFT))
        .unwrap()
        .contains("OXPM_REPORT"));
}

#[test]
fn no_mutation_accepts_an_agent_or_a_dry_run() {
    let temp = tempfile::tempdir().unwrap();
    let state = temp.path();
    config(state, "operator", ordinary_entries());
    let service = DraftService::new(state.into());

    for args in [
        &add_args("REPORT", EXPIRY)[..],
        &["remove", "REPORT"],
        &["generate"],
    ] {
        refusal(
            handle(&service, &call(args, "ai", false), now()),
            "human_required",
        );
        refusal(
            handle(&service, &call(args, "human", true), now()),
            "live_required",
        );
    }
    for args in [&["list"][..], &["explain", "REPORT"]] {
        refusal(
            handle(&service, &call(args, "ai", true), now()),
            "human_required",
        );
    }
    success(handle(&service, &call(&["list"], "human", true), now()));
    assert!(!state.join(STORE).exists());
    assert!(!state.join(DRAFT).exists());
}

#[test]
fn a_denied_command_and_a_redirected_draft_directory_are_refused() {
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let outside = dir.path().join("outside");
    fs::create_dir(&outside).unwrap();
    let service = DraftService::new(state.clone());
    config(
        &state,
        "operator",
        vec![entry("REPORT", "/fixture/bin/VIM.sample", &[], "root")],
    );
    refusal(
        run(&service, &add_args("REPORT", EXPIRY), now()),
        "denied_program",
    );
    assert!(!state.join(STORE).exists());

    config(&state, "operator", ordinary_entries());
    success(run(&service, &add_args("REPORT", EXPIRY), now()));
    symlink(&outside, state.join("generated")).unwrap();
    refusal(run(&service, &["generate"], now()), "state_unavailable");
    assert_eq!(fs::read_dir(outside).unwrap().count(), 0);
}
