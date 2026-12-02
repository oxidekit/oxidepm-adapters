//! Fixtures for source files and inbox response checks.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

use serde_json::{json, Value};

use super::{api, free_port, listening, schema, wait_for, Env};

pub const QUESTIONS: &str = "/api/questions";
pub const NEW: &str = "2099-01-01T12:00:00Z";
pub const OLD: &str = "2001-01-01T12:00:00Z";

pub fn start_web(extra: &str) -> (Env, u16) {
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

pub fn source_path(env: &Env, name: &str) -> PathBuf {
    env.state_dir().join("sources").join(name)
}

pub fn write_source(env: &Env, name: &str, bytes: impl AsRef<[u8]>) -> fs::File {
    let path = source_path(env, name);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, bytes).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    fs::File::open(path).unwrap()
}

pub fn write_lines(env: &Env, name: &str, rows: &[Value]) -> fs::File {
    let mut contents = String::new();
    for row in rows {
        contents.push_str(&row.to_string());
        contents.push('\n');
    }
    write_source(env, name, contents)
}

pub fn get(port: u16, route: &str) -> Value {
    let reply = api(port, "GET", route, "");
    assert_eq!(reply.status, 200, "{route}: {}", reply.body);
    reply.json()
}

pub fn question(id: &str, at: &str) -> Value {
    json!({
        "id": id, "text": "Which build?", "options": ["debug", "release"],
        "recommended_default": "debug", "timeout_secs": 60, "kind": "choice",
        "status": "answered", "asked_by": "build runner", "asked_at": at
    })
}

pub fn answer(id: &str) -> Value {
    json!({
        "id": id, "answer": "debug", "kind": "option", "actor": "human:web", "at": NEW
    })
}

pub fn check_contract(schema: &str, reply: &Value) {
    let schema = serde_json::from_str(schema).unwrap();
    schema::check(&schema, reply).unwrap();
}
