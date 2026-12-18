//! Read-only dashboard sources through the sandboxed adapter.

mod support;

use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::time::{Duration, SystemTime};

use oxidepm_time::Timestamp;
use serde_json::{json, Value};
use support::inbox::{get, source_path, start_web, write_source};
use support::{api_with, schema, KEY};

const ROADMAP: &str = "/api/roadmap";
const RELEASE: &str = "/api/roadmap/release";
const PRESENCE: &str = "/api/presence";
const RELEASE_FILE: &str = "roadmap-release.json";
const GOLDEN: &str = include_str!("../../ledger/tests/golden/export-json.json");
const PRESENCE_FILE: &str = include_str!("fixtures/presence.json");

fn bad_shape() -> Value {
    json!({"status": "unavailable", "reason": "bad_shape"})
}

#[test]
fn the_golden_export_is_available_without_private_values() {
    let (env, port) = start_web("[sources.roadmap]\nstale_after_secs = 10\n");
    let file = write_source(&env, RELEASE_FILE, GOLDEN);
    file.set_modified(SystemTime::now() - Duration::from_secs(60))
        .unwrap();
    let modified =
        Timestamp::from_system_time(file.metadata().unwrap().modified().unwrap()).unwrap();
    let export: Value = serde_json::from_str(GOLDEN).unwrap();
    let reply = get(port, RELEASE);
    assert_eq!(
        reply,
        json!({"status": "ok", "stale_since": modified, "data": export})
    );
    assert!(!reply.to_string().contains("CANARY-PRIVATE-7f3a"));
    assert_eq!(
        get(port, ROADMAP),
        json!({"status":"ok", "data":[{"name":"release", "percent":56}]})
    );
}

#[test]
fn malformed_exports_are_unavailable() {
    let (env, port) = start_web("");
    let export: Value = serde_json::from_str(GOLDEN).unwrap();
    for (label, field, value) in [
        ("extra", "/rows/0/title", json!("ordinary title")),
        ("controls", "/rows/0/title", json!("title\u{1b}")),
        (
            "private ref",
            "/rows/0/evidence/1/ref",
            json!("internal-123"),
        ),
        ("partial page", "/next_after", json!("alpha")),
        ("invalid steps", "/rows/0/steps", json!(11)),
        ("wrong ledger", "/name", json!("another")),
    ] {
        let mut data = export.clone();
        *data.pointer_mut(field).unwrap() = value;
        if label == "extra" {
            data["rows"][0]["detail_private"] = json!("CANARY-PRIVATE-7f3a");
        }
        write_source(&env, RELEASE_FILE, data.to_string());
        assert_eq!(get(port, RELEASE), bad_shape(), "{label}");
        assert_eq!(get(port, ROADMAP), bad_shape(), "{label}");
    }
}

#[test]
fn source_files_must_be_bounded_regular_private_utf8() {
    let (env, port) = start_web("");
    write_source(&env, "other.json", GOLDEN);
    let other = source_path(&env, "other.json");
    let path = other.with_file_name(RELEASE_FILE);
    symlink(&other, &path).unwrap();
    assert_eq!(get(port, RELEASE), bad_shape());
    fs::remove_file(&path).unwrap();

    write_source(&env, RELEASE_FILE, GOLDEN);
    fs::set_permissions(&path, fs::Permissions::from_mode(0o660)).unwrap();
    assert_eq!(get(port, RELEASE), bad_shape());
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();

    let mut oversized = GOLDEN.as_bytes().to_vec();
    oversized.resize(192 * 1024 + 1, b' ');
    write_source(&env, RELEASE_FILE, &oversized);
    assert_eq!(get(port, RELEASE), bad_shape());
    oversized.pop();
    write_source(&env, RELEASE_FILE, oversized);
    assert_eq!(get(port, RELEASE)["status"], "ok");

    write_source(&env, RELEASE_FILE, [0xff]);
    assert_eq!(get(port, RELEASE), bad_shape());
}

#[test]
fn the_list_keeps_other_ledgers_when_one_is_unavailable() {
    let (env, port) = start_web("");
    write_source(&env, RELEASE_FILE, "bad file");
    let export = GOLDEN.replace(r#""name":"release""#, r#""name":"platform""#);
    write_source(&env, "roadmap-platform.json", export);
    write_source(&env, "roadmap-.json", GOLDEN);
    assert_eq!(
        get(port, ROADMAP),
        json!({"status":"ok", "data":[
            {"name":"platform", "percent":56},
            {"name":"release", "status":"unavailable", "reason":"bad_shape"}
        ]})
    );
    for i in 0..7 {
        let name = format!("platform-{i}");
        write_source(
            &env,
            &format!("roadmap-{name}.json"),
            GOLDEN.replace(r#""name":"release""#, &format!(r#""name":"{name}""#)),
        );
    }
    assert_eq!(get(port, ROADMAP), bad_shape());
    assert_eq!(get(port, "/api/roadmap/platform"), bad_shape());
}

#[test]
fn presence_checks_the_schema_and_rejects_full_accounts() {
    let (env, port) = start_web("");
    let data: Value = serde_json::from_str(PRESENCE_FILE).unwrap();
    let schema: Value =
        serde_json::from_str(include_str!("../schemas/presence.schema.json")).unwrap();
    schema::check(&schema, &data).unwrap();
    for host in data["hosts"].as_array().unwrap() {
        schema::check(&schema["$defs"]["host"], host).unwrap();
        for agent in host["agents"].as_array().unwrap() {
            schema::check(&schema["$defs"]["agent"], agent).unwrap();
        }
    }
    write_source(&env, "presence.json", PRESENCE_FILE);
    let reply = get(port, PRESENCE);
    assert_eq!(reply["status"], "ok");
    assert_eq!(reply["data"]["hosts"][0]["stale"], true);
    assert!(reply["data"]["hosts"][0]["agents"][0]["identity_age_secs"].is_number());

    for mask in ["ab***@***", "alice@example.org", "alice***", "éèêëé***"] {
        let mut data = data.clone();
        data["hosts"][0]["agents"][0]["account_mask"] = json!(mask);
        write_source(&env, "presence.json", data.to_string());
        assert_eq!(get(port, PRESENCE), bad_shape(), "{mask}");
    }
    let mut data = data;
    data["hosts"][0]["agents"][0]["AccessToken"] = json!("private-value");
    write_source(&env, "presence.json", data.to_string());
    assert_eq!(get(port, PRESENCE), bad_shape());
}

#[test]
fn missing_sources_leave_the_page_available() {
    let (_env, port) = start_web("");
    for route in [ROADMAP, RELEASE, PRESENCE] {
        assert_eq!(get(port, route), json!({"status":"unavailable"}), "{route}");
    }
    assert_eq!(api_with(port, "GET", "/", &[], "").status, 200);
}

#[test]
fn the_new_sources_use_the_existing_cors_and_read_only_routes() {
    let (_env, port) = start_web("origin = 'http://localhost:3000'");
    for path in [ROADMAP, RELEASE, PRESENCE] {
        let get = |origin| {
            api_with(
                port,
                "GET",
                path,
                &[("X-API-Key", KEY), ("Origin", origin)],
                "",
            )
        };
        assert_eq!(
            get("http://elsewhere.example").header("access-control-allow-origin"),
            None
        );
        assert_eq!(
            get("http://localhost:3000").header("access-control-allow-origin"),
            Some("http://localhost:3000")
        );
        assert_eq!(
            api_with(port, "POST", path, &[("X-API-Key", KEY)], "").status,
            405
        );
    }
}
