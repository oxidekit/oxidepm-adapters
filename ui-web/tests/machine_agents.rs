//! Machine and agent sources through the sandboxed web adapter.

mod support;

use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use oxidepm_time::Timestamp;
use serde_json::{json, Value};
use support::*;

const MACHINE: &str = "/api/machine";
const AGENTS: &str = "/api/agents";
const DEADLINE: &str = "2099-06-01T12:00:00Z";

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

fn source_path(env: &Env, name: &str) -> PathBuf {
    let dir = env.state_dir().join("sources");
    fs::create_dir_all(&dir).unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    dir.join(name)
}

fn write_source(env: &Env, name: &str, value: impl AsRef<[u8]>) -> PathBuf {
    let path = source_path(env, name);
    fs::write(&path, value).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    path
}

fn get(port: u16, route: &str) -> Value {
    let reply = api(port, "GET", route, "");
    assert_eq!(reply.status, 200, "{route}: {}", reply.body);
    reply.json()
}

fn guard_status() -> Value {
    json!({
        "schema_version": 2,
        "state": "ok",
        "metrics": {"load_1m": {
            "value": 1.25, "level": "ok", "availability": "available",
            "sampler_stale": false, "reason": "below threshold"
        }},
        "slots": {"build": 4},
        "slot_reasons": []
    })
}

fn hold(env: &Env, name: &str, reason: &str, until: Option<&str>) -> Value {
    let started = env.start_app(name, "sleep 60", false);
    assert_eq!(started["type"], "started", "{started}");
    let reply = env.rpc(json!({
        "type": "set_hold", "app": {"by": "name", "value": name},
        "reason": reason, "expires": until
    }));
    assert_eq!(reply["type"], "ok", "{reply}");
    started["id"].clone()
}

#[test]
fn machine_matches_the_schema() {
    let (env, port) = start("");
    let schema: Value =
        serde_json::from_str(include_str!("../schemas/machine.schema.json")).unwrap();
    let mut status = guard_status();
    for version in [2, 3] {
        status["schema_version"] = json!(version);
        write_source(&env, "machine.json", status.to_string());
        let reply = get(port, MACHINE);
        schema::check(&schema, &reply["data"]).unwrap();
        assert_eq!(
            reply,
            json!({"status": "ok", "stale_since": null, "data": status})
        );
        status = json!({"state": "new_state", "metrics": {}, "extra": ["value"]});
    }
}

#[test]
fn a_missing_file_is_unavailable_not_an_error() {
    let (_env, port) = start("");
    assert_eq!(
        get(port, MACHINE),
        json!({"status": "unavailable", "stale_since": null, "data": null})
    );
}

#[test]
fn a_stale_file_carries_stale_since() {
    let (env, port) = start("[sources.machine]\nstale_after_secs = 10\n");
    let status = guard_status();
    let path = write_source(&env, "machine.json", status.to_string());
    let file = fs::File::open(path).unwrap();
    // This file would be fresh with the default threshold.
    file.set_modified(SystemTime::now() - Duration::from_secs(60))
        .unwrap();
    let reply = get(port, MACHINE);
    assert_eq!(reply["status"], "ok");
    assert_eq!(reply["data"], status);
    let stale_since = Timestamp::parse_rfc3339(reply["stale_since"].as_str().unwrap()).unwrap();
    assert_eq!(
        stale_since,
        Timestamp::from_system_time(file.metadata().unwrap().modified().unwrap()).unwrap()
    );
}

#[test]
fn an_invalid_json_file_is_unavailable() {
    let (env, port) = start("");
    for bytes in [
        "{",
        "[]",
        "{}",
        r#"{"schema_version":2,"state":"ok","metrics":[]}"#,
    ] {
        write_source(&env, "machine.json", bytes);
        assert_eq!(
            get(port, MACHINE),
            json!({"status": "unavailable", "stale_since": null, "data": null})
        );
    }
    write_source(
        &env,
        "agents.json",
        r#"{"slots":[],"resets":[{"agent":"worker","resets_at":"tomorrow"}]}"#,
    );
    assert_eq!(
        get(port, AGENTS),
        json!({
            "status": "unavailable", "stale_since": null,
            "data": {"slots": [], "resets": [], "holds": []}
        })
    );
}

#[test]
fn secret_looking_keys_in_the_file_are_never_served() {
    let (env, port) = start("");
    let mut status = guard_status();
    status["private_key"] = json!("hidden");
    status["extra"] = json!([{"nested": {"AccessToken": "hidden", "reading": 5}}]);
    write_source(&env, "machine.json", status.to_string());
    let reply = get(port, MACHINE);
    assert_eq!(reply["status"], "ok");
    assert!(reply["data"].get("private_key").is_none(), "{reply}");
    assert_eq!(reply["data"]["extra"], json!([{"nested": {"reading": 5}}]));
}

#[test]
fn symlink_oversize_and_group_writable_source_files_are_ignored() {
    let (env, port) = start("");
    let path = source_path(&env, "machine.json");
    let valid = write_source(&env, "other.json", guard_status().to_string());
    symlink(valid, &path).unwrap();
    assert_eq!(get(port, MACHINE)["status"], "unavailable");
    fs::remove_file(&path).unwrap();

    let mut status = guard_status();
    status["extra"] = json!("x".repeat(256 * 1024));
    write_source(&env, "machine.json", status.to_string());
    assert_eq!(get(port, MACHINE)["status"], "unavailable");

    write_source(&env, "machine.json", guard_status().to_string());
    assert_eq!(get(port, MACHINE)["status"], "ok");
    fs::set_permissions(path, fs::Permissions::from_mode(0o660)).unwrap();
    assert_eq!(get(port, MACHINE)["status"], "unavailable");
}

#[test]
fn agents_show_live_holds_without_any_file() {
    let (env, port) = start("");
    let id = hold(&env, "held-worker", "Maintenance", None);
    assert_eq!(
        get(port, AGENTS),
        json!({
            "status": "ok", "stale_since": null,
            "data": {"slots": [], "resets": [], "holds": [
                {"app": "held-worker", "id": id, "reason": "Maintenance", "until": null, "source": "daemon"}
            ]}
        })
    );
}

#[test]
fn agents_merge_file_slots_with_live_holds() {
    let (env, port) = start("");
    let id = hold(&env, "held-worker", "Awaiting capacity", Some(DEADLINE));
    let file = json!({
        "slots": [{"pool": "build", "used": 1, "max": 4}],
        "resets": [{"agent": "worker", "resets_at": DEADLINE}],
        "holds": [{"app": "from-a-file", "reason": "Ignored"}]
    });
    let schema: Value =
        serde_json::from_str(include_str!("../schemas/agents.schema.json")).unwrap();
    schema::check(&schema, &file).unwrap();
    let path = write_source(&env, "agents.json", file.to_string());
    let modified = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    fs::File::open(path)
        .unwrap()
        .set_modified(modified)
        .unwrap();
    let reply = get(port, AGENTS);
    assert_eq!(
        reply,
        json!({
            "status": "ok", "stale_since": Timestamp::from_system_time(modified).unwrap(),
            "data": {"slots": file["slots"], "resets": file["resets"], "holds": [
                {"app": "held-worker", "id": id, "reason": "Awaiting capacity", "until": DEADLINE, "source": "daemon"}
            ]}
        })
    );
}

#[test]
fn hold_reasons_are_cleaned() {
    let (env, port) = start("");
    hold(
        &env,
        "held-worker",
        "Awaiting \u{2068}capacity\u{2069}",
        None,
    );
    assert_eq!(
        get(port, AGENTS)["data"]["holds"][0]["reason"],
        "Awaiting capacity"
    );
}

#[test]
fn the_new_routes_need_key_and_host() {
    let (_env, port) = start("");
    let addr = format!("127.0.0.1:{port}");
    let wrong_key = [("X-API-Key", "wrong-key-wrong-key-wrong")];
    for (path, key_status) in GET_ROUTES {
        for headers in [&[][..], &wrong_key] {
            let reply = api_with(port, "GET", path, headers, "");
            assert_eq!(reply.status, key_status, "{path}: {}", reply.body);
        }
        let reply = request_with(
            &addr,
            "GET",
            path,
            Some("wrong.invalid"),
            &[("X-API-Key", KEY)],
            "",
        )
        .unwrap();
        assert_eq!(reply.status, 403, "{path}: {}", reply.body);
    }
    // With the right headers both new handlers are registered.
    assert_eq!(get(port, MACHINE)["status"], "unavailable");
    assert_eq!(get(port, AGENTS)["status"], "ok");
}
