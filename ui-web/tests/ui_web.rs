//! The web adapter against the real `oxidepmd`: a private home per test, the adapter built here,
//! packaged, imported by its pinned hash and enabled, then driven over HTTP and WebSocket and
//! with the daemon's own requests. The sandbox is the real one, so the ports the manifest lists
//! are the ones that can be bound; each test lists its own free port in its copy of the manifest.

mod support;

use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::TcpStream;
use std::time::Duration;

use serde_json::{json, Value};
use support::*;

fn start() -> (Env, u16) {
    start_with("")
}

fn start_with_controls() -> (Env, u16) {
    start_with("controls = true\n")
}

fn start_with(extra_config: &str) -> (Env, u16) {
    let port = free_port();
    let env = Env::new(port, extra_config);
    assert!(
        wait_for(20, || listening(port)),
        "the adapter does not listen: {}\n{}",
        env.adapter_stderr(),
        env.daemon_stderr()
    );
    (env, port)
}

fn app_pid(env: &Env, name: &str) -> Option<u64> {
    let status = env.rpc(json!({ "type": "status" }));
    status["apps"]
        .as_array()?
        .iter()
        .find(|a| a["spec"]["name"] == name)?["state"]["pid"]
        .as_u64()
}

fn app_count(env: &Env) -> usize {
    env.rpc(json!({ "type": "status" }))["apps"]
        .as_array()
        .map_or(0, Vec::len)
}

/// The adapter's own files and logs, the daemon's logs and the audit trail, as one text.
fn everything_written(env: &Env) -> String {
    let mut text = env.adapter_stderr() + &env.daemon_stderr() + &env.adapter_info().to_string();
    for dir in ["audit", "logs"] {
        let Ok(entries) = std::fs::read_dir(env.home.join(dir)) else {
            continue;
        };
        for entry in entries.flatten() {
            if let Ok(mut file) = std::fs::File::open(entry.path()) {
                let mut s = String::new();
                let _ = file.read_to_string(&mut s);
                text.push_str(&s);
            }
        }
    }
    text
}

// ---- who may ask -------------------------------------------------------------------------------

#[cfg(target_os = "linux")]
#[test]
fn bundled_web_adapter_serves_authenticated_status() {
    use oxidepm_runtime_testkit::{Adapter, Env as BundleEnv};

    let port = free_port();
    let manifest_dir = tempfile::tempdir().unwrap();
    std::fs::write(
        manifest_dir.path().join("manifest.json"),
        manifest_for(port, false),
    )
    .unwrap();
    let adapter = Adapter::new(
        manifest_dir.path().to_str().unwrap(),
        env!("CARGO_BIN_EXE_oxidepm-ui-web"),
    );
    let mut env = BundleEnv::with_bundle(&[&adapter], &[]);
    let state = env.adapter_state_dir("ui-web");
    std::fs::write(
        state.join("config.toml"),
        format!("listen = \"127.0.0.1:{port}\"\nkey = \"{KEY}\"\n"),
    )
    .unwrap();
    env.install_bundled("ui-web");
    assert!(wait_for(20, || listening(port)), "{}", env.daemon_stderr());

    let reply = env.start("bundled-web", "cmd", "/bin/sleep", &["30"], &env.project());
    assert_eq!(reply["type"], "started", "{reply}");
    let health = api_with(port, "GET", "/api/health", &[], "");
    assert_eq!(health.status, 200, "{}", health.body);
    assert_eq!(health.json(), json!({"ok": true}));
    let unkeyed = api_with(port, "GET", "/api/processes", &[], "");
    assert_eq!(unkeyed.status, 401, "{}", unkeyed.body);
    let keyed = api(port, "GET", "/api/processes", "");
    assert_eq!(keyed.status, 200, "{}", keyed.body);
    assert_eq!(keyed.json()["data"][0]["spec"]["name"], "bundled-web");
}

#[test]
fn loopback_without_key_is_refused() {
    let (env, port) = start();
    assert_eq!(
        env.start_app("secret-app-name", "sleep 60", false)["type"],
        "started"
    );
    let before = app_count(&env);
    let protected_reads = GET_ROUTES
        .into_iter()
        .filter(|&(_, status)| status == 401)
        .map(|(path, _)| ("GET", path, ""));
    for (method, path, body) in protected_reads.chain([
        (
            "POST",
            "/api/processes",
            r#"{"name":"x","command":"true","cwd":"/tmp"}"#,
        ),
        ("POST", "/api/processes/secret-app-name/stop", ""),
        ("POST", "/api/processes/secret-app-name/restart", ""),
        ("DELETE", "/api/processes/all", ""),
        ("POST", "/api/save", ""),
        ("POST", "/api/resurrect", ""),
    ]) {
        for headers in [
            vec![],
            vec![("X-API-Key", "wrong-key-wrong-key-wrong")],
            vec![("X-API-Key", "")],
        ] {
            let r = api_with(port, method, path, &headers, body);
            assert_eq!(r.status, 401, "{method} {path} {headers:?}: {}", r.body);
            assert!(!r.body.contains("secret-app-name"), "{}", r.body);
        }
    }
    assert!(matches!(Ws::connect(port, &[]), Err(WsError::Refused(401))));
    assert_eq!(app_count(&env), before, "nothing was created");
    assert!(
        app_pid(&env, "secret-app-name").is_some(),
        "and the app was not touched"
    );
    // with the key all of it works
    let r = api(port, "GET", "/api/processes", "");
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["data"][0]["spec"]["name"], "secret-app-name");
}

#[test]
fn rebound_host_header_is_refused() {
    let (_env, port) = start();
    let addr = format!("127.0.0.1:{port}");
    let key = [("X-API-Key", KEY)];
    // the page's own name, pointed at 127.0.0.1 by its DNS, arrives as the Host header
    for host in [
        format!("evil.example:{port}"),
        "evil.example".to_string(),
        format!("127.0.0.1:{}", port.wrapping_add(1)),
        format!("localhost.evil.example:{port}"),
        "127.0.0.1".to_string(),
    ] {
        let reads = GET_ROUTES.into_iter().map(|(path, _)| ("GET", path));
        for (method, path) in reads.chain([("POST", "/api/processes/x/restart")]) {
            let r = request_with(&addr, method, path, Some(&host), &key, "").unwrap();
            assert_eq!(
                r.status, 403,
                "{method} {path} with Host {host}: {}",
                r.body
            );
        }
    }
    // no Host at all
    assert_eq!(
        request_with(&addr, "GET", "/api/health", None, &key, "")
            .unwrap()
            .status,
        403
    );
    // an upgrade too
    assert!(matches!(
        Ws::connect(
            port,
            &[
                ("Host", &format!("evil.example:{port}")),
                ("X-API-Key", KEY)
            ]
        ),
        Err(WsError::Refused(403))
    ));
    // the names that are the same place are fine
    for host in [addr.clone(), format!("localhost:{port}")] {
        assert_eq!(
            request_with(&addr, "GET", "/api/processes", Some(&host), &key, "")
                .unwrap()
                .status,
            200,
            "{host}"
        );
    }
}

#[test]
fn cross_origin_websocket_upgrade_is_refused() {
    let (_env, port) = start();
    for origin in [
        "http://evil.example",
        "null",
        "http://127.0.0.1",
        &format!("http://127.0.0.1:{}", port.wrapping_add(1)),
        &format!("http://localhost:{port}"),
        &format!("https://127.0.0.1:{port}"),
    ] {
        let refused = Ws::connect(port, &[("X-API-Key", KEY), ("Origin", origin)]);
        assert!(
            matches!(refused, Err(WsError::Refused(403))),
            "Origin {origin}: no stream"
        );
    }
    let origin = format!("http://127.0.0.1:{port}");
    assert!(matches!(
        Ws::connect(port, &[("Origin", &origin)]),
        Err(WsError::Refused(401))
    ));
    let mut ws = match Ws::connect(port, &[("X-API-Key", KEY), ("Origin", &origin)]) {
        Ok(ws) => ws,
        Err(WsError::Refused(code)) => panic!("refused with {code}"),
        Err(WsError::Other(e)) => panic!("{e}"),
    };
    assert_eq!(ws.next_json(10).unwrap()["type"], "hello");

    // a client that is not a browser sends none
    let mut ws = match Ws::connect(port, &[("X-API-Key", KEY)]) {
        Ok(ws) => ws,
        Err(WsError::Refused(code)) => panic!("refused with {code}"),
        Err(WsError::Other(e)) => panic!("{e}"),
    };
    assert_eq!(ws.next_json(10).unwrap()["type"], "hello");
}

#[test]
fn state_changing_requests_from_another_origin_are_refused() {
    let (env, port) = start_with_controls();
    assert_eq!(env.start_app("web", "sleep 60", false)["type"], "started");
    let pid = app_pid(&env, "web");
    for (method, path) in [
        ("POST", "/api/processes/web/restart"),
        ("POST", "/api/processes/web/stop"),
        ("DELETE", "/api/processes/web"),
        ("POST", "/api/save"),
    ] {
        let r = api_with(
            port,
            method,
            path,
            &[("X-API-Key", KEY), ("Origin", "http://evil.example")],
            "",
        );
        assert_eq!(r.status, 403, "{method} {path}: {}", r.body);
        // and no CORS header that would let that page read the answer
        assert!(r.header("access-control-allow-origin").is_none());
    }
    assert_eq!(app_pid(&env, "web"), pid, "the app was not touched");
    // the same request without an Origin goes through
    assert_eq!(
        api(port, "POST", "/api/processes/web/restart", "").status,
        200
    );
}

#[test]
fn the_configured_origin_may_call_and_stream() {
    let port = free_port();
    let env = Env::new(port, "origin = \"http://localhost:3000\"\n");
    assert!(
        wait_for(20, || listening(port)),
        "the adapter does not listen: {}\n{}",
        env.adapter_stderr(),
        env.daemon_stderr()
    );
    let from_page = [("X-API-Key", KEY), ("Origin", "http://localhost:3000")];
    let r = api_with(port, "GET", "/api/processes", &from_page, "");
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(
        r.header("access-control-allow-origin"),
        Some("http://localhost:3000"),
        "{:?}",
        r.headers
    );
    // the preflight carries no key
    let addr = format!("127.0.0.1:{port}");
    let pre = request_with(
        &addr,
        "OPTIONS",
        "/api/processes/x/restart",
        Some(&addr),
        &[
            ("Origin", "http://localhost:3000"),
            ("Access-Control-Request-Method", "POST"),
        ],
        "",
    )
    .unwrap();
    assert_eq!(pre.status, 204, "{}", pre.body);
    assert_eq!(
        pre.header("access-control-allow-origin"),
        Some("http://localhost:3000"),
        "{:?}",
        pre.headers
    );
    let other = request_with(
        &addr,
        "OPTIONS",
        "/api/processes/x/restart",
        Some(&addr),
        &[("Origin", "http://evil.example")],
        "",
    )
    .unwrap();
    assert_eq!(other.status, 403, "{}", other.body);
    match Ws::connect(port, &from_page) {
        Ok(mut ws) => assert_eq!(
            ws.next_json(10).map(|m| m["type"].clone()),
            Some(json!("hello")),
            "the stream starts with a hello"
        ),
        Err(WsError::Refused(code)) => panic!(
            "the configured origin was refused with {code}: {}",
            env.adapter_stderr()
        ),
        Err(WsError::Other(e)) => panic!("the stream did not open: {e}: {}", env.adapter_stderr()),
    }
    let foreign = Ws::connect(
        port,
        &[("X-API-Key", KEY), ("Origin", "http://localhost:3001")],
    );
    assert!(
        matches!(foreign, Err(WsError::Refused(403))),
        "another origin gets no stream"
    );
}

#[test]
fn allowed_hosts_let_a_proxy_name_through() {
    let port = free_port();
    let env = Env::new(
        port,
        &format!("allowed_hosts = [\"pm.example.org\", \"pm.example.org:{port}\"]\n"),
    );
    assert!(wait_for(20, || listening(port)), "{}", env.adapter_stderr());
    let addr = format!("127.0.0.1:{port}");
    for host in ["pm.example.org", "PM.example.org"] {
        assert_eq!(
            request_with(
                &addr,
                "GET",
                "/api/processes",
                Some(host),
                &[("X-API-Key", KEY)],
                ""
            )
            .unwrap()
            .status,
            200,
            "{host}"
        );
    }
    // the key is still needed behind a proxy
    assert_eq!(
        request_with(
            &addr,
            "GET",
            "/api/processes",
            Some("pm.example.org"),
            &[],
            ""
        )
        .unwrap()
        .status,
        401
    );
    assert_eq!(
        request_with(
            &addr,
            "GET",
            "/api/processes",
            Some("other.example.org"),
            &[("X-API-Key", KEY)],
            ""
        )
        .unwrap()
        .status,
        403
    );
}

// ---- the key ------------------------------------------------------------------------------------

#[test]
fn the_first_start_makes_a_private_key_and_the_verb_shows_it_once() {
    let port = free_port();
    // settings and no key: the adapter adds one, keeps the settings and the old file
    let env = Env::with(
        port,
        Some(&format!("listen = \"127.0.0.1:{port}\"\n")),
        false,
    );
    assert!(wait_for(20, || listening(port)), "{}", env.adapter_stderr());
    let config = std::fs::read_to_string(env.config_path()).unwrap();
    let key = config
        .lines()
        .find_map(|l| l.strip_prefix("key = \""))
        .and_then(|l| l.strip_suffix('"'))
        .expect("a key in config.toml")
        .to_string();
    assert_eq!(key.len(), 64, "{config}");
    assert!(config.contains(&format!("listen = \"127.0.0.1:{port}\"")));
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(env.config_path())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }
    assert!(backup_path(&env.config_path()).exists());
    // not yet shown: the adapter's log says where, not what
    assert!(!everything_written(&env).contains(&key));

    let first = env.cli(&["web"]);
    assert_eq!(first.code, 0, "{}", first.all());
    assert!(
        first.stdout.contains(&format!("key: {key}")),
        "{}",
        first.all()
    );
    assert!(
        first
            .stdout
            .contains(&format!("listens on http://127.0.0.1:{port}")),
        "{}",
        first.stdout
    );
    assert!(
        first.stdout.contains("level lifecycle, scope opted-in"),
        "{}",
        first.stdout
    );
    let second = env.cli(&["web", "status"]);
    assert_eq!(second.code, 0);
    assert!(
        !second.all().contains(&key),
        "the key is shown once: {}",
        second.all()
    );
    assert!(second.stdout.contains("new-key"), "{}", second.stdout);

    // the key works, the test key does not
    let addr = format!("127.0.0.1:{port}");
    assert_eq!(
        request_with(
            &addr,
            "GET",
            "/api/processes",
            Some(&addr),
            &[("X-API-Key", &key)],
            ""
        )
        .unwrap()
        .status,
        200
    );
    assert_eq!(api(port, "GET", "/api/processes", "").status, 401);
    // and it is in no log, no audit line and no `adapter info`
    assert!(!everything_written(&env).contains(&key));
}

#[test]
fn new_key_replaces_the_key_at_once_and_prints_it_once() {
    let (env, port) = start();
    assert_eq!(api(port, "GET", "/api/processes", "").status, 200);
    let run = env.cli(&["web", "new-key"]);
    assert_eq!(run.code, 0, "{}", run.all());
    let new = run
        .stdout
        .lines()
        .find_map(|l| l.strip_prefix("key: "))
        .expect("the new key is printed")
        .to_string();
    assert_ne!(new, KEY);
    assert_eq!(
        api(port, "GET", "/api/processes", "").status,
        401,
        "the old key is dead"
    );
    let addr = format!("127.0.0.1:{port}");
    assert_eq!(
        request_with(
            &addr,
            "GET",
            "/api/processes",
            Some(&addr),
            &[("X-API-Key", &new)],
            ""
        )
        .unwrap()
        .status,
        200
    );
    // the old file is kept
    assert!(std::fs::read_to_string(backup_path(&env.config_path()))
        .unwrap()
        .contains(KEY));
    assert!(std::fs::read_to_string(env.config_path())
        .unwrap()
        .contains(&new));
    // survives a restart of the adapter
    env.restart_adapter(false);
    assert!(wait_for(20, || listening(port)));
    assert_eq!(
        request_with(
            &addr,
            "GET",
            "/api/processes",
            Some(&addr),
            &[("X-API-Key", &new)],
            ""
        )
        .unwrap()
        .status,
        200
    );
    // never shown again
    let status = env.cli(&["web"]);
    assert!(!status.all().contains(&new), "{}", status.all());
    let written = everything_written(&env);
    assert!(
        !written.contains(&new) && !written.contains(KEY),
        "a key is in a log or the audit trail"
    );
    // an unknown word is a usage error
    let bad = env.cli(&["web", "frobnicate"]);
    assert_eq!(bad.code, 2, "{}", bad.all());
    assert!(bad.stderr.contains("usage"), "{}", bad.stderr);
}

#[test]
fn a_broken_configuration_binds_nothing_and_says_why() {
    let port = free_port();
    let config = format!("listen = \"127.0.0.1:{port}\"\nkey = \"short\"\n");
    let env = Env::with(port, Some(&config), false);
    assert_eq!(env.adapter_info()["state"], "ready", "the adapter runs");
    assert!(
        wait_for(10, || env.adapter_stderr().contains("nothing is listening")),
        "{}",
        env.adapter_stderr()
    );
    assert!(!listening(port));
    let status = env.cli(&["web"]);
    assert!(
        status.stdout.contains("is not listening") && status.stdout.contains("at least 24"),
        "{}",
        status.stdout
    );
    // the file was not replaced
    assert_eq!(std::fs::read_to_string(env.config_path()).unwrap(), config);
    let new_key = env.cli(&["web", "new-key"]);
    assert_eq!(new_key.code, 1, "{}", new_key.all());
    assert_eq!(std::fs::read_to_string(env.config_path()).unwrap(), config);
}

#[test]
fn process_observation_requires_procfs() {
    let dir = tempfile::tempdir().unwrap();
    let error = adapter_pids_in(&dir.path().join("proc"), dir.path()).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::NotFound);
}

#[test]
fn listener_observation_requires_both_tcp_tables() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("tcp"), "sl local_address rem_address st\n").unwrap();
    let error = listen_addresses_in(dir.path(), 9615).unwrap_err();
    assert!(error.contains("tcp6"), "{error}");
}

#[test]
fn the_shipped_defaults_listen_on_loopback_only_and_make_their_own_key() {
    if listening(9615) {
        eprintln!("skipped: something already listens on 9615");
        return;
    }
    // no configuration at all: the default address of the manifest, a key of its own
    let env = Env::with(9615, None, false);
    assert!(
        wait_for(20, || listening(9615)),
        "{}\n{}",
        env.adapter_stderr(),
        env.daemon_stderr()
    );
    let on = listen_addresses(9615);
    assert!(!on.is_empty());
    assert!(
        on.iter()
            .all(|a| a.ends_with(":0100007F") || a.ends_with(":00000000000000000000000001000000")),
        "only loopback: {on:?}"
    );
    let shown = env.cli(&["web"]);
    let key = shown
        .stdout
        .lines()
        .find_map(|l| l.strip_prefix("key: "))
        .expect("the key is shown")
        .to_string();
    assert_eq!(
        api_with(9615, "GET", "/api/processes", &[("X-API-Key", &key)], "").status,
        200
    );
    assert_eq!(api_with(9615, "GET", "/api/processes", &[], "").status, 401);
}

// ---- what it may do -----------------------------------------------------------------------------

#[test]
fn health_answers_only_ok_and_there_is_no_metrics() {
    let (_env, port) = start();
    let r = api_with(port, "GET", "/api/health", &[], "");
    assert_eq!(r.status, 200);
    assert_eq!(r.body.trim(), r#"{"ok":true}"#);
    for path in ["/metrics", "/api/metrics"] {
        assert_eq!(api(port, "GET", path, "").status, 404, "{path}");
    }
    let shell = api(port, "GET", "/", "");
    assert_eq!(shell.status, 200);
    assert_eq!(
        shell.header("content-type"),
        Some("text/html; charset=utf-8")
    );
    assert!(shell.body.contains("<title>OxidePM Dashboard</title>"));
}

#[test]
fn the_default_scope_is_the_apps_that_opted_in() {
    let (env, port) = start_with_controls();
    assert_eq!(
        env.start_app_with("mine", "sleep 60", false, &[], true)["type"],
        "started"
    );
    assert_eq!(
        env.start_app_with("other", "sleep 60", false, &[], false)["type"],
        "started"
    );
    let (mine, other) = (env.wait_running("mine"), env.wait_running("other"));
    let info = env.adapter_info();
    assert_eq!(info["grant"]["host"]["level"], "lifecycle", "{info}");
    assert_eq!(info["grant"]["host"]["scope"], "opted-in", "{info}");
    // everything can be looked at
    let list = api(port, "GET", "/api/processes", "").json();
    assert_eq!(list["data"].as_array().unwrap().len(), 2);
    assert_eq!(api(port, "GET", "/api/processes/other", "").status, 200);
    // an app that did not opt in cannot be touched
    for action in ["stop", "restart"] {
        let r = api(port, "POST", &format!("/api/processes/other/{action}"), "");
        assert_eq!(r.status, 403, "{action}: {}", r.body);
        assert_eq!(r.json()["code"], "E_POLICY_DENIED");
        assert!(
            r.json()["error"].as_str().unwrap().contains("adapters"),
            "{}",
            r.body
        );
    }
    assert_eq!(app_pid(&env, "other"), Some(u64::from(other)));
    // one that did can be restarted
    let r = api(port, "POST", "/api/processes/mine/restart", "");
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(
        wait_for(20, || app_pid(&env, "mine")
            .is_some_and(|p| p != u64::from(mine))),
        "the app was not restarted"
    );
    // and all-or-nothing: `all` includes one that did not opt in
    assert_eq!(api(port, "POST", "/api/processes/all/stop", "").status, 403);
    assert_eq!(
        api(port, "POST", "/api/processes/mine/stop", "").status,
        200
    );
}

#[test]
fn what_the_adapter_does_is_audited_as_the_adapter() {
    let (env, port) = start_with_controls();
    assert_eq!(env.start_app("web", "sleep 60", false)["type"], "started");
    assert_eq!(
        api(port, "POST", "/api/processes/web/restart", "").status,
        200
    );
    let log = env.home.join("audit").join("audit.jsonl");
    assert!(
        wait_for(10, || {
            std::fs::read_to_string(&log)
                .unwrap_or_default()
                .lines()
                .any(|l| {
                    l.contains(r#""actor":{"class":"adapter","label":"ui-web""#)
                        && l.contains(r#""op":"restart""#)
                        && l.contains(r#""decision":"allow""#)
                })
        }),
        "{}",
        std::fs::read_to_string(&log).unwrap_or_default()
    );
}

#[test]
fn at_the_default_level_it_cannot_create_delete_or_flush() {
    let (env, port) = start_with_controls();
    assert_eq!(env.start_app("web", "sleep 60", false)["type"], "started");
    let before = app_count(&env);
    // creating: refused by the adapter, with the reason, whatever the body is
    for body in [
        r#"{"name":"x","command":"true","cwd":"/tmp"}"#,
        "{}",
        "nonsense",
    ] {
        let r = api(port, "POST", "/api/processes", body);
        assert_eq!(r.status, 403, "{body}: {}", r.body);
        assert!(
            r.json()["error"].as_str().unwrap().contains("admin"),
            "{}",
            r.body
        );
    }
    // deleting: refused by the daemon
    let r = api(port, "DELETE", "/api/processes/web", "");
    assert_eq!(r.status, 403, "{}", r.body);
    assert_eq!(r.json()["code"], "E_POLICY_DENIED");
    let r = api(port, "DELETE", "/api/processes/all?confirm=all", "");
    assert_eq!(r.status, 403, "{}", r.body);
    assert_eq!(app_count(&env), before);
}

#[test]
fn an_adapter_with_the_admin_level_creates_cmd_apps_and_deletes_only_what_is_confirmed() {
    let port = free_port();
    let env = Env::new_admin(port, "controls = true\n");
    assert!(
        wait_for(20, || listening(port)),
        "{}\n{}",
        env.adapter_stderr(),
        env.daemon_stderr()
    );
    assert_eq!(env.adapter_info()["grant"]["host"]["level"], "admin");
    let project = env.project();
    // a directory that looks like a node project: nothing is guessed from it
    std::fs::write(
        project.join("package.json"),
        r#"{"name":"p","scripts":{"start":"true"}}"#,
    )
    .unwrap();
    let cwd = project.to_str().unwrap();

    // refused before the daemon is asked, and the adapter survives each
    for (body, why) in [
        (
            json!({ "name": "x", "command": "sleep", "cwd": "." }),
            "absolute",
        ),
        (
            json!({ "name": "x", "command": "sleep", "cwd": "relative/dir" }),
            "absolute",
        ),
        (
            json!({ "name": "bad name!", "command": "sleep", "cwd": cwd }),
            "invalid app name",
        ),
        (
            json!({ "name": "../x", "command": "sleep", "cwd": cwd }),
            "invalid app name",
        ),
        (
            json!({ "name": "all", "command": "sleep", "cwd": cwd }),
            "reserved",
        ),
        (
            json!({ "name": "x", "command": "sleep", "cwd": cwd, "watch": true }),
            "unknown field",
        ),
        (
            json!({ "name": "x", "command": "sleep", "cwd": cwd, "runtime": "No Such;" }),
            "runtime",
        ),
    ] {
        let r = api(port, "POST", "/api/processes", &body.to_string());
        assert_eq!(r.status, 400, "{body}: {}", r.body);
        assert!(
            r.json()["error"].as_str().unwrap().contains(why),
            "{body}: {}",
            r.body
        );
    }
    assert_eq!(app_count(&env), 0);
    assert_eq!(
        api(port, "GET", "/api/processes", "").status,
        200,
        "still alive"
    );

    // a good one: the runtime is cmd, not npm
    let r = api(
        port,
        "POST",
        "/api/processes",
        &json!({ "name": "made", "command": "sleep", "args": ["60"], "cwd": cwd }).to_string(),
    );
    assert_eq!(r.status, 200, "{}", r.body);
    let shown = api(port, "GET", "/api/processes/made", "").json();
    assert_eq!(shown["data"]["spec"]["mode"], "cmd", "{shown}");
    assert_eq!(shown["data"]["spec"]["cwd"], cwd);
    assert!(
        shown["data"]["spec"]["adapters"].get("ui-web").is_some(),
        "the scope opted-in needs it"
    );
    env.wait_running("made");

    // delete all needs the field; one app by name does not
    assert_eq!(api(port, "DELETE", "/api/processes/all", "").status, 400);
    assert_eq!(app_count(&env), 1);
    assert_eq!(
        api(port, "DELETE", "/api/processes/all", r#"{"confirm":"all"}"#).status,
        200
    );
    assert_eq!(app_count(&env), 0);
}

// ---- the stream ---------------------------------------------------------------------------------

#[test]
fn the_websocket_carries_events_the_daemon_made() {
    let (env, port) = start();
    let mut ws = Ws::connect(port, &[("X-API-Key", KEY)])
        .ok()
        .expect("connect");
    assert_eq!(ws.next_json(10).unwrap()["type"], "hello");

    // a start and a stop made through the daemon's socket as a person: nothing in this adapter made them
    assert_eq!(
        env.start_app("watched", "sleep 60", false)["type"],
        "started"
    );
    let started = ws
        .wait_for(15, |m| {
            m["type"] == "event" && m["kind"] == "started" && m["app"]["name"] == "watched"
        })
        .expect("a started event");
    assert_eq!(started["family"], "lifecycle");
    assert!(
        started["seq"].as_u64().is_some() && started["at"].is_string(),
        "{started}"
    );
    let pid = env.wait_running("watched");

    // a crash the supervisor sees by itself
    let killed = std::process::Command::new("kill")
        .args(["-9", &pid.to_string()])
        .status()
        .unwrap();
    assert!(killed.success());
    let crashed = ws
        .wait_for(15, |m| {
            m["type"] == "event"
                && m["app"]["name"] == "watched"
                && matches!(m["kind"].as_str(), Some("crashed" | "errored"))
        })
        .expect("a crash event");
    assert_eq!(crashed["data"]["exit_signal"], 9, "{crashed}");

    // a stop made through the daemon's socket (the crashed app is past stopping, so another one)
    assert_eq!(
        env.start_app("second", "sleep 60", false)["type"],
        "started"
    );
    env.wait_running("second");
    let _ = env.rpc(json!({ "type": "stop", "selector": { "by": "name", "value": "second" } }));
    let stopped = ws.wait_for(15, |m| {
        m["type"] == "event" && m["kind"] == "stopped" && m["app"]["name"] == "second"
    });
    assert!(stopped.is_some(), "a stopped event");
    // and the restart by the CLI
    let run = env.cli(&["restart", "second"]);
    assert_eq!(run.code, 0, "{}", run.all());
    assert!(ws
        .wait_for(15, |m| m["type"] == "event"
            && m["kind"] == "started"
            && m["app"]["name"] == "second")
        .is_some());
}

#[test]
fn the_websocket_key_travels_as_a_subprotocol_never_in_the_url() {
    let (_env, port) = start();
    let offered = format!("oxidepm.v1, oxidepm-key.{KEY}");
    let ws = Ws::connect(port, &[("Sec-WebSocket-Protocol", &offered)])
        .ok()
        .expect("the subprotocol key is accepted");
    assert_eq!(
        ws.protocol.as_deref(),
        Some("oxidepm.v1"),
        "the key is not echoed back as the protocol"
    );
    let wrong = "oxidepm.v1, oxidepm-key.not-the-key-not-the-key-not";
    assert!(matches!(
        Ws::connect(port, &[("Sec-WebSocket-Protocol", wrong)]),
        Err(WsError::Refused(401))
    ));
    // in the URL it counts for nothing
    assert!(matches!(
        Ws::connect_path(port, &format!("/ws?key={KEY}"), &[]),
        Err(WsError::Refused(401))
    ));
    assert!(matches!(
        Ws::connect_path(port, &format!("/ws?api_key={KEY}&token={KEY}"), &[]),
        Err(WsError::Refused(401))
    ));
    // and a subprotocol is not a key for the REST routes
    let addr = format!("127.0.0.1:{port}");
    let r = request_with(
        &addr,
        "GET",
        "/api/processes",
        Some(&addr),
        &[("Sec-WebSocket-Protocol", &offered)],
        "",
    )
    .unwrap();
    assert_eq!(r.status, 401);
}

#[test]
fn key_rotation_disconnects_existing_event_streams() {
    let (env, port) = start();
    let mut old = Ws::connect(port, &[("X-API-Key", KEY)])
        .ok()
        .expect("connect with the old key");
    assert_eq!(old.next_json(10).unwrap()["type"], "hello");

    let run = env.cli(&["web", "new-key"]);
    assert_eq!(run.code, 0, "{}", run.all());
    let key = run
        .stdout
        .lines()
        .find_map(|line| line.strip_prefix("key: "))
        .unwrap();
    assert!(
        old.disconnected(),
        "the stream authenticated with the old key stayed open"
    );
    assert!(matches!(
        Ws::connect(port, &[("X-API-Key", KEY)]),
        Err(WsError::Refused(401))
    ));
    let mut new = Ws::connect(port, &[("X-API-Key", key)])
        .ok()
        .expect("connect after rotation");
    assert_eq!(new.next_json(10).unwrap()["type"], "hello");
    assert_eq!(
        env.start_app("after-rotation", "sleep 60", false)["type"],
        "started"
    );
    assert!(new
        .wait_for(15, |m| m["kind"] == "started"
            && m["app"]["name"] == "after-rotation")
        .is_some());
}

#[test]
fn the_websocket_log_excludes_client_text() {
    let (env, port) = start();
    let mut ws = Ws::connect(port, &[("X-API-Key", KEY)]).ok().unwrap();
    assert_eq!(ws.next_json(10).unwrap()["type"], "hello");
    let text = "hello\nui-web: FORGED LINE\r\n\u{1b}[31mred";
    ws.send_text(text);
    assert!(
        wait_for(10, || env.adapter_stderr().contains("is ignored")),
        "{}",
        env.adapter_stderr()
    );
    let log = env.adapter_stderr();
    assert!(
        !log.lines().any(|l| l.starts_with("ui-web: FORGED")),
        "a client forged a log line:\n{log}"
    );
    assert!(!log.contains('\u{1b}'));
    assert!(
        !log.contains("FORGED LINE"),
        "client text leaked into stderr"
    );
    assert!(
        log.contains(&format!("text ({} bytes)", text.len())),
        "{log}"
    );
    // the socket still works for the events afterwards
    assert_eq!(env.start_app("after", "sleep 60", false)["type"], "started");
    assert!(ws
        .wait_for(15, |m| m["kind"] == "started"
            && m["app"]["name"] == "after")
        .is_some());
}

#[test]
fn only_so_many_event_streams_and_connections_at_once() {
    let (env, port) = start();
    // 16 streams are allowed; the 17th is told to come back later
    let mut streams = Vec::new();
    for _ in 0..16 {
        let mut stream = Ws::connect(port, &[("X-API-Key", KEY)])
            .ok()
            .expect("a stream");
        assert_eq!(stream.next_json(10).expect("stream hello")["type"], "hello");
        streams.push(stream);
    }
    assert!(matches!(
        Ws::connect(port, &[("X-API-Key", KEY)]),
        Err(WsError::Refused(503))
    ));
    drop(streams);
    assert!(
        wait_for(10, || env
            .cli(&["web", "status"])
            .stdout
            .lines()
            .any(|line| line == "event streams connected: 0")),
        "the event streams did not close"
    );
    let connect = || {
        let stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        stream
    };
    let health = format!("GET /api/health HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n");
    // A response on each keep-alive connection proves the server has accepted all 64.
    let idle: Vec<_> = (0..64)
        .map(|_| {
            let mut stream = connect();
            stream.write_all(health.as_bytes()).unwrap();
            stream
        })
        .collect();
    for (index, stream) in idle.iter().enumerate() {
        let mut status = String::new();
        BufReader::new(stream)
            .read_line(&mut status)
            .unwrap_or_else(|error| panic!("connection {}: {error}", index + 1));
        assert_eq!(
            status.trim_end(),
            "HTTP/1.1 200 OK",
            "connection {}",
            index + 1
        );
    }
    let mut extra = connect();
    let result = extra
        .write_all(health.as_bytes())
        .and_then(|()| extra.read(&mut [0]));
    assert!(
        matches!(&result, Ok(0))
            || matches!(&result, Err(error) if matches!(error.kind(), ErrorKind::ConnectionReset | ErrorKind::BrokenPipe)),
        "the connection over the cap was not closed: {result:?}"
    );
    drop(idle);
    let addr = format!("127.0.0.1:{port}");
    assert!(
        wait_for(10, || request_with(
            &addr,
            "GET",
            "/api/processes",
            Some(&addr),
            &[("X-API-Key", KEY)],
            ""
        )
        .is_ok_and(|reply| reply.status == 200)),
        "after they leave it answers again"
    );
    assert!(
        wait_for(10, || Ws::connect(port, &[("X-API-Key", KEY)]).is_ok()),
        "a freed stream slot is usable again"
    );
}

// ---- the data ----------------------------------------------------------------------------------

#[test]
fn logs_of_a_tag_come_from_every_app_that_has_it() {
    let (env, port) = start();
    assert_eq!(
        env.start_app_with(
            "one",
            "echo hello-from-one; sleep 60",
            false,
            &["grp"],
            true
        )["type"],
        "started"
    );
    assert_eq!(
        env.start_app_with(
            "two",
            "echo hello-from-two; sleep 60",
            false,
            &["grp"],
            true
        )["type"],
        "started"
    );
    assert_eq!(
        env.start_app_with(
            "three",
            "echo not-in-the-group; sleep 60",
            false,
            &["other"],
            true
        )["type"],
        "started"
    );
    let mut body = Value::Null;
    assert!(
        wait_for(20, || {
            body = api(port, "GET", "/api/processes/@grp/logs", "").json();
            let text = body["data"].to_string();
            text.contains("hello-from-one") && text.contains("hello-from-two")
        }),
        "{body}"
    );
    let lines: Vec<String> = body["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| l.as_str().unwrap().to_string())
        .collect();
    assert!(
        lines
            .iter()
            .any(|l| l.starts_with("[one] ") && l.contains("hello-from-one")),
        "{lines:?}"
    );
    assert!(
        lines
            .iter()
            .any(|l| l.starts_with("[two] ") && l.contains("hello-from-two")),
        "{lines:?}"
    );
    assert!(
        !lines.iter().any(|l| l.contains("not-in-the-group")),
        "{lines:?}"
    );
    // one app, no tag: the lines as they are
    let single = api(port, "GET", "/api/processes/one/logs?lines=5", "").json();
    assert!(
        single["data"].to_string().contains("hello-from-one")
            && !single["data"].to_string().contains("[one]"),
        "{single}"
    );
    assert_eq!(
        api(port, "GET", "/api/processes/@nobody/logs", "").status,
        404
    );
    assert_eq!(api(port, "GET", "/api/processes/all/logs", "").status, 400);
}

#[test]
fn hammering_the_api_is_answered_by_the_adapter_and_never_gets_it_struck() {
    let (env, port) = start();
    assert_eq!(env.start_app("web", "sleep 60", false)["type"], "started");
    // the list is one question to the daemon a second
    for _ in 0..200 {
        assert_eq!(api(port, "GET", "/api/processes", "").status, 200);
    }
    // a call that is not cached is cut off by the adapter's own rate, long before the daemon's
    let mut codes = Vec::new();
    for _ in 0..200 {
        codes.push(api(port, "GET", "/api/processes/web", "").status);
    }
    assert!(codes.iter().all(|c| *c == 200 || *c == 429), "{codes:?}");
    assert!(codes.contains(&429), "the adapter's rate was never reached");
    assert!(codes.contains(&200));
    // The adapter refills one token every 50 ms.
    let mut status = 0;
    assert!(
        wait_for_at_interval(10, Duration::from_millis(50), || {
            let reply = api(port, "GET", "/api/processes/web", "");
            status = reply.status;
            assert!(matches!(status, 200 | 429), "HTTP {status}: {}", reply.body);
            status == 200
        }),
        "the limiter did not recover: HTTP {status}"
    );
    assert_eq!(
        env.adapter_info()["state"],
        "ready",
        "the daemon did not strike the adapter"
    );
}

#[test]
fn a_body_over_the_limit_is_refused() {
    let (_env, port) = start_with_controls();
    let big = format!(
        r#"{{"name":"x","command":"{}","cwd":"/tmp"}}"#,
        "a".repeat(100_000)
    );
    let r = api(port, "POST", "/api/processes", &big);
    assert!(r.status == 413 || r.status == 403, "{}", r.status); // 403 at the default level; the limit applies before the body is read
    let r = api(port, "DELETE", "/api/processes/web", &"x".repeat(100_000));
    assert_eq!(r.status, 413, "{}", r.body);
}

#[test]
fn the_adapter_stays_up_when_apps_come_and_go() {
    let (env, port) = start();
    for i in 0..5 {
        let name = format!("app{i}");
        assert_eq!(env.start_app(&name, "sleep 60", false)["type"], "started");
    }
    assert_eq!(
        api(port, "POST", "/api/processes/@none/restart", "").status,
        404
    );
    env.stop_all();
    env.delete_all();
    assert_eq!(
        api(port, "GET", "/api/processes", "").json()["data"],
        json!([])
    );
    let pids_before = env.adapter_pids();
    assert_eq!(pids_before.len(), 1, "{pids_before:?}");
    env.restart_adapter(false);
    assert!(wait_for(20, || listening(port)));
    assert_eq!(env.adapter_pids().len(), 1);
}

#[test]
fn controls_false_keeps_legacy_lifecycle_routes_read_only() {
    let (env, port) = start();
    assert_eq!(env.start_app("web", "sleep 60", false)["type"], "started");
    let pid = env.wait_running("web");
    for (method, path, body) in [
        (
            "POST",
            "/api/processes",
            r#"{"name":"x","command":"sleep","args":["1"],"cwd":"/tmp"}"#,
        ),
        ("DELETE", "/api/processes/web", ""),
        ("POST", "/api/processes/web/stop", ""),
        ("POST", "/api/processes/web/restart", ""),
        ("POST", "/api/save", ""),
        ("POST", "/api/resurrect", ""),
    ] {
        let r = api(port, method, path, body);
        assert!(
            matches!(r.status, 404 | 405),
            "{method} {path} returned {}: {}",
            r.status,
            r.body
        );
    }
    assert_eq!(app_pid(&env, "web"), Some(u64::from(pid)));
}

#[test]
fn non_human_actors_cannot_reveal_or_rotate_the_web_key() {
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;
    use std::process::Command;

    let state = tempfile::tempdir().unwrap();
    let port = free_port();
    std::fs::write(
        state.path().join("config.toml"),
        format!("listen = \"127.0.0.1:{port}\"\n"),
    )
    .unwrap();
    let (protocol, child_io) = UnixStream::pair().unwrap();
    protocol
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_oxidepm-ui-web"))
        .env("OXIDEPM_ADAPTER_PROTOCOLS", "1")
        .stdin(OwnedFd::from(child_io.try_clone().unwrap()))
        .stdout(OwnedFd::from(child_io))
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let mut reader = BufReader::new(protocol);
    let mut next_id = 0u64;
    let mut call = |method: &str, params: Value| -> (i64, String, String) {
        next_id += 1;
        let id = next_id;
        let frame = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        serde_json::to_writer(reader.get_mut(), &frame).unwrap();
        reader.get_mut().write_all(b"\n").unwrap();
        let (mut stdout, mut stderr) = (String::new(), String::new());
        loop {
            let mut line = String::new();
            assert_ne!(reader.read_line(&mut line).unwrap(), 0);
            let msg: Value = serde_json::from_str(&line).unwrap();
            match msg["method"].as_str() {
                Some("invoke.output") => match msg["params"]["stream"].as_str().unwrap() {
                    "stdout" => stdout.push_str(msg["params"]["text"].as_str().unwrap()),
                    "stderr" => stderr.push_str(msg["params"]["text"].as_str().unwrap()),
                    _ => {}
                },
                None if msg["id"] == id => {
                    let code = msg["result"]["exit_code"].as_i64().unwrap_or(0);
                    return (code, stdout, stderr);
                }
                _ => {}
            }
        }
    };
    let version = env!("CARGO_PKG_VERSION");
    call(
        "initialize",
        json!({
            "protocols": [1],
            "host": {"name": "oxidepmd", "version": version},
            "adapter": {"name": "ui-web", "version": version},
            "kind": "service",
            "grant": {"level": "read", "scope": "opted-in"},
            "paths": {"state": state.path()},
            "limits": {"max_line": 262144, "max_in_flight": 32, "event_queue": 1024}
        }),
    );
    let before = std::fs::read_to_string(state.path().join("config.toml")).unwrap();
    for class in ["ai", "system", "adapter"] {
        let (code, stdout, _) = call(
            "command.invoke",
            json!({
                "verb": "web", "argv": ["status"], "cwd": "/", "dry_run": false,
                "actor": {"class": class, "label": "bot"}
            }),
        );
        assert_eq!(code, 0, "{class}");
        assert!(
            !stdout.contains("This is the only time the key is shown"),
            "{class} revealed one-time key: {stdout}"
        );
        let (code, _, stderr) = call(
            "command.invoke",
            json!({
                "verb": "web", "argv": ["new-key"], "cwd": "/", "dry_run": false,
                "actor": {"class": class, "label": "bot"}
            }),
        );
        assert_eq!(code, 1, "{class}");
        assert!(stderr.contains("only a human actor"), "{class}: {stderr}");
    }
    assert_eq!(
        std::fs::read_to_string(state.path().join("config.toml")).unwrap(),
        before
    );
    let (code, stdout, _) = call(
        "command.invoke",
        json!({
            "verb": "web", "argv": ["status"], "cwd": "/", "dry_run": false,
            "actor": {"class": "human", "label": "operator"}
        }),
    );
    assert_eq!(code, 0);
    assert!(
        stdout.contains("This is the only time the key is shown"),
        "human did not receive unshown key: {stdout}"
    );
    let _ = child.kill();
    let _ = child.wait();
}
