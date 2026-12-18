mod support;

use std::fs;
use std::net::SocketAddr;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;

use oxidepm_adapter_kit::manifest_check::{assert_guarded_manifest, Allowances};
use oxidepm_adapter_proto::manifest::Manifest;
use oxidepm_adapter_proto::messages::ActorView;
use oxidepm_adapter_proto::permissions::{Enforce, NetworkMode};
use oxidepm_adapter_repo::RepoCommands;
use oxidepm_core::paths::Paths;
use oxidepm_runtime_testkit::wait_for;
use serde_json::{json, Value};
use support::{configure, Fixture, Service};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::oneshot;

const CANARY_TOKEN: &str = "SYNTHETIC_CI_CANARY_9f8e7d6c5b4a";

struct FakeResponse {
    status: u16,
    reason: &'static str,
    headers: Vec<(String, String)>,
    body: String,
}

impl FakeResponse {
    fn json(status: u16, body: Value) -> Self {
        Self {
            status,
            reason: reason_phrase(status),
            headers: vec![("Content-Type".into(), "application/json".into())],
            body: body.to_string(),
        }
    }

    fn text(status: u16, body: impl Into<String>) -> Self {
        Self {
            status,
            reason: reason_phrase(status),
            headers: vec![("Content-Type".into(), "text/plain; charset=utf-8".into())],
            body: body.into(),
        }
    }

    fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }
}

fn reason_phrase(status: u16) -> &'static str {
    match status {
        200 => "OK",
        302 => "Found",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        500 => "Internal Server Error",
        _ => "Status",
    }
}

struct FakeServer {
    addr: SocketAddr,
    requests: Arc<AtomicUsize>,
    shutdown: Option<oneshot::Sender<()>>,
    thread: Option<thread::JoinHandle<()>>,
}

impl FakeServer {
    fn start<F>(handler: F) -> Self
    where
        F: Fn(&str, &str) -> FakeResponse + Send + Sync + 'static,
    {
        let requests = Arc::new(AtomicUsize::new(0));
        let requests_bg = Arc::clone(&requests);
        let handler = Arc::new(handler);
        let (addr_tx, addr_rx) = std::sync::mpsc::channel();
        let (shutdown_tx, mut shutdown_rx) = oneshot::channel::<()>();

        let thread = thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("build test tokio runtime");
            rt.block_on(async move {
                let listener = TcpListener::bind("127.0.0.1:0")
                    .await
                    .expect("bind loopback fake server");
                let addr = listener.local_addr().expect("local addr");
                addr_tx.send(addr).expect("send bound addr");

                loop {
                    tokio::select! {
                        _ = &mut shutdown_rx => break,
                        accepted = listener.accept() => {
                            let Ok((mut stream, _)) = accepted else { break };
                            let requests_conn = Arc::clone(&requests_bg);
                            let handler_conn = Arc::clone(&handler);
                            tokio::spawn(async move {
                                let mut buf = Vec::new();
                                let mut chunk = [0u8; 4096];
                                loop {
                                    match stream.read(&mut chunk).await {
                                        Ok(0) => break,
                                        Ok(n) => {
                                            buf.extend_from_slice(&chunk[..n]);
                                            if buf.windows(4).any(|w| w == b"\r\n\r\n") || buf.len() > 64 * 1024 {
                                                break;
                                            }
                                        }
                                        Err(_) => return,
                                    }
                                }
                                if buf.is_empty() {
                                    return;
                                }
                                requests_conn.fetch_add(1, Ordering::SeqCst);
                                let raw = String::from_utf8_lossy(&buf);
                                let first_line = raw.lines().next().unwrap_or("");
                                let mut parts = first_line.split_whitespace();
                                let method = parts.next().unwrap_or("GET");
                                let target = parts.next().unwrap_or("/");
                                let resp = handler_conn(method, target);
                                let mut out = format!(
                                    "HTTP/1.1 {} {}\r\nContent-Length: {}\r\nConnection: close\r\n",
                                    resp.status,
                                    resp.reason,
                                    resp.body.len(),
                                );
                                for (k, v) in resp.headers {
                                    out.push_str(&format!("{k}: {v}\r\n"));
                                }
                                out.push_str("\r\n");
                                out.push_str(&resp.body);
                                let _ = stream.write_all(out.as_bytes()).await;
                                let _ = stream.shutdown().await;
                            });
                        }
                    }
                }
            });
        });

        let addr = addr_rx.recv().expect("receive fake server address");
        Self {
            addr,
            requests,
            shutdown: Some(shutdown_tx),
            thread: Some(thread),
        }
    }

    fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn count(&self) -> usize {
        self.requests.load(Ordering::SeqCst)
    }
}

impl Drop for FakeServer {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

fn write_token(state: &Path, rel: &str, value: &str, mode: u32) {
    let path = state.join(rel);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(&path, value).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
}

fn ci_config(base_url: &str, allowed_hosts: &str, token_file: &str, extra: &str) -> String {
    format!(
        r#"[repo.ci]
provider = "github"
base_url = "{base_url}"
allowed_hosts = {allowed_hosts}
repository = "acme/widget"
token_file = "{token_file}"
{extra}
"#
    )
}

#[test]
fn manifest_and_readme_disclose_adapter_checked_outbound_network() {
    let manifest_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("manifest.json");
    assert_guarded_manifest(
        &manifest_path,
        Allowances {
            required_enforcement: &[Enforce::FsRead, Enforce::FsWrite, Enforce::Spawn],
            ..Allowances::default()
        },
    );

    let bytes = fs::read(&manifest_path).unwrap();
    let manifest = Manifest::parse(&bytes).unwrap();
    assert_eq!(manifest.permissions.network.mode, NetworkMode::Outbound);
    assert_eq!(manifest.permissions.network.hosts, vec!["api.github.com"]);
    assert_eq!(
        manifest.permissions.requires_enforcement,
        vec![Enforce::FsRead, Enforce::FsWrite, Enforce::Spawn]
    );
    let desc_lower = manifest.description.to_ascii_lowercase();
    assert!(
        desc_lower.contains("cannot enforce destination hosts in the kernel")
            || desc_lower.contains("not enforced per host"),
        "manifest description must disclose kernel outbound limit: {}",
        manifest.description
    );
    assert!(
        desc_lower.contains("allow-list") || desc_lower.contains("allowlist"),
        "manifest description must mention adapter host allow-list: {}",
        manifest.description
    );

    let readme = fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("README.md"))
        .expect("read repo/README.md");
    assert!(
        readme.contains("## CI watcher"),
        "README missing CI watcher section"
    );
    let readme_lower = readme.to_ascii_lowercase();
    assert!(
        readme_lower.contains("not enforced per host")
            || readme_lower.contains("cannot enforce destination hosts"),
        "README must state outbound hosts are checked by the adapter and not per host by the kernel"
    );
    assert!(
        !readme_lower.contains("disables network access"),
        "README must not claim the manifest disables network access"
    );
}

#[test]
fn happy_path_extracts_scrubbed_truncated_failures_and_audits_cleanly() {
    let fixture = Fixture::new();
    let log_body = format!(
        "2026-12-06T10:00:00Z INFO compiling crate\n\
         test ok_one ... ok\n\
         \x1b[31mFAILED\x1b[0m test_alpha \u{202e}bidi\x07 bell\n\
         error[E0308]: mismatched types {long}\n\
         thread 'main' panicked at src/lib.rs:42: {canary}\n\
         AssertionError: expected 1 got 2\n\
         --- FAIL: TestBeta (0.01s)\n\
         test result: FAILED. 1 passed; 4 failed\n",
        long = "x".repeat(200),
        canary = CANARY_TOKEN,
    );
    let server = FakeServer::start(move |_method, target| match target {
        "/repos/acme/widget" => FakeResponse::json(
            200,
            json!({
                "full_name": "acme/widget",
                "permissions": {"pull": true, "push": false, "admin": false, "maintain": false}
            }),
        )
        .with_header("X-OAuth-Scopes", "actions:read, metadata:read"),
        t if t.starts_with("/repos/acme/widget/actions/runs?branch=main") => FakeResponse::json(
            200,
            json!({
                "workflow_runs": [{
                    "id": 9001,
                    "status": "completed",
                    "conclusion": "failure",
                    "head_branch": "main"
                }]
            }),
        ),
        "/repos/acme/widget/actions/runs/9001/jobs?per_page=50" => FakeResponse::json(
            200,
            json!({
                "jobs": [
                    {
                        "id": 501,
                        "name": "lint",
                        "status": "completed",
                        "conclusion": "success",
                        "steps": []
                    },
                    {
                        "id": 502,
                        "name": format!("unit-tests {CANARY_TOKEN}"),
                        "status": "completed",
                        "conclusion": "failure",
                        "steps": [
                            {"name": "Checkout", "conclusion": "success"},
                            {"name": "Run cargo test", "conclusion": "failure"}
                        ]
                    }
                ]
            }),
        ),
        "/repos/acme/widget/actions/jobs/502/logs" => FakeResponse::text(200, log_body.clone()),
        other => FakeResponse::text(404, format!("unexpected path {other}")),
    });

    let service = Service::start_with_hosts(&fixture.repo, None, &["127.0.0.1"]);
    write_token(
        &service.state(),
        "tokens/ci.token",
        &format!("{CANARY_TOKEN}\n"),
        0o600,
    );
    configure(
        &service.state(),
        &fixture.repo,
        &ci_config(
            &server.base_url(),
            r#"["127.0.0.1"]"#,
            "tokens/ci.token",
            "max_failure_lines = 4\nmax_line_bytes = 80",
        ),
    );

    let (run, result) = service.run(&["ci", "example", "--branch", "main", "--json"]);
    assert_eq!(run.code, 0, "{}", run.all());
    assert_eq!(result["schema"], 1);
    assert_eq!(result["untrusted_remote_text"], true);
    assert_eq!(result["alert_echo"], false);
    assert_eq!(result["repository"], "acme/widget");
    assert_eq!(result["branch"], "main");
    assert_eq!(result["run_id"], 9001);
    assert_eq!(result["status"], "completed");
    assert_eq!(result["conclusion"], "failure");
    assert_eq!(result["truncated"], true);
    assert!(
        result["note"]
            .as_str()
            .unwrap_or("")
            .to_ascii_lowercase()
            .contains("untrusted"),
        "{result}"
    );

    let failures = result["failures"].as_array().expect("failures array");
    assert_eq!(failures.len(), 4, "{failures:?}");
    for line in failures {
        let s = line.as_str().expect("string failure line");
        assert!(s.len() <= 80, "line exceeded max_line_bytes: {s:?}");
        assert!(!s.contains('\x1b'), "ESC remained: {s:?}");
        assert!(!s.contains("[31m"), "ANSI sequence remained: {s:?}");
        assert!(!s.contains('\u{202e}'), "bidi control remained: {s:?}");
        assert!(!s.contains('\x07'), "BEL control remained: {s:?}");
        assert!(!s.contains("INFO compiling"), "non-failure leaked: {s:?}");
        assert!(!s.contains("ok_one"), "passing line leaked: {s:?}");
    }
    let joined = failures
        .iter()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(joined.contains("FAILED"), "{joined}");
    assert!(joined.contains("Run cargo test"), "{joined}");

    // Canary token must not appear anywhere.
    assert!(!run.all().contains(CANARY_TOKEN), "{}", run.all());
    assert!(!service.env.daemon_stderr().contains(CANARY_TOKEN));

    // Audit note recorded cleanly without token or remote log text.
    let audit_log = Paths::new(&service.env.home).audit_log();
    assert!(
        wait_for(5, || {
            fs::read_to_string(&audit_log).is_ok_and(|contents| {
                contents
                    .lines()
                    .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                    .any(|entry| {
                        entry["adapter"]["name"] == "repo" && entry["adapter"]["event"] == "note"
                    })
            })
        }),
        "{}",
        fs::read_to_string(&audit_log).unwrap_or_default()
    );
    let audit_text = fs::read_to_string(&audit_log).unwrap();
    assert!(!audit_text.contains(CANARY_TOKEN), "{audit_text}");
    assert!(!audit_text.contains("test_alpha"), "{audit_text}");
}

#[test]
fn write_scoped_tokens_are_refused_by_header_and_permissions() {
    for (label, mode) in [
        ("oauth_header", 0u8),
        ("custom_header", 1),
        ("perm_push", 2),
        ("perm_admin", 3),
        ("perm_maintain", 4),
    ] {
        let fixture = Fixture::new();
        let non_probe_hits = Arc::new(AtomicUsize::new(0));
        let non_probe_bg = Arc::clone(&non_probe_hits);
        let server = FakeServer::start(move |_method, target| {
            if target == "/repos/acme/widget" {
                match mode {
                    0 => FakeResponse::json(
                        200,
                        json!({"permissions": {"pull": true, "push": false, "admin": false, "maintain": false}}),
                    )
                    .with_header("X-OAuth-Scopes", "repo"),
                    1 => FakeResponse::json(
                        200,
                        json!({"permissions": {"pull": true, "push": false, "admin": false, "maintain": false}}),
                    )
                    .with_header("X-OxidePM-Token-Scopes", "actions:read, write:packages"),
                    2 => FakeResponse::json(
                        200,
                        json!({"permissions": {"pull": true, "push": true, "admin": false, "maintain": false}}),
                    ),
                    3 => FakeResponse::json(
                        200,
                        json!({"permissions": {"pull": true, "push": false, "admin": true, "maintain": false}}),
                    ),
                    _ => FakeResponse::json(
                        200,
                        json!({"permissions": {"pull": true, "push": false, "admin": false, "maintain": true}}),
                    ),
                }
            } else {
                non_probe_bg.fetch_add(1, Ordering::SeqCst);
                FakeResponse::json(200, json!({"workflow_runs": []}))
            }
        });

        let service = Service::start_with_hosts(&fixture.repo, None, &["127.0.0.1"]);
        write_token(&service.state(), "tokens/ci.token", CANARY_TOKEN, 0o600);
        configure(
            &service.state(),
            &fixture.repo,
            &ci_config(
                &server.base_url(),
                r#"["127.0.0.1"]"#,
                "tokens/ci.token",
                "",
            ),
        );

        let (run, result) = service.run(&["ci", "example", "--branch", "main", "--json"]);
        assert_eq!(run.code, 2, "{label}: {}", run.all());
        assert_eq!(result["code"], "WRITE_TOKEN_REFUSED", "{label}: {result}");
        assert!(result.get("failures").is_none(), "{label}: {result}");
        assert_eq!(non_probe_hits.load(Ordering::SeqCst), 0, "{label}");
        assert!(!run.all().contains(CANARY_TOKEN), "{label}: {}", run.all());
    }
}

#[test]
fn host_allowlist_and_redirects_are_refused() {
    let fixture = Fixture::new();
    let target_server = FakeServer::start(|_m, _t| FakeResponse::text(200, "FAILED redirected"));
    let redirect_target = format!("{}/secret-log", target_server.base_url());
    let primary = FakeServer::start(move |_m, target| {
        if target == "/repos/acme/widget" {
            FakeResponse::json(
                200,
                json!({"permissions": {"pull": true, "push": false, "admin": false, "maintain": false}}),
            )
        } else {
            FakeResponse::text(302, "moved").with_header("Location", redirect_target.clone())
        }
    });

    let service = Service::start_with_hosts(&fixture.repo, None, &["127.0.0.1"]);
    write_token(&service.state(), "tokens/ci.token", CANARY_TOKEN, 0o600);

    // (a) base_url host not in allowed_hosts -> refused before connect.
    configure(
        &service.state(),
        &fixture.repo,
        &ci_config(
            &primary.base_url(),
            r#"["api.github.com"]"#,
            "tokens/ci.token",
            "",
        ),
    );
    let (run, result) = service.run(&["ci", "example", "--branch", "main", "--json"]);
    assert_eq!(run.code, 2, "{}", run.all());
    assert_eq!(result["code"], "host_not_allowed", "{result}");
    assert_eq!(primary.count(), 0);

    // (b) 302 redirect is refused and target server gets 0 requests.
    configure(
        &service.state(),
        &fixture.repo,
        &ci_config(
            &primary.base_url(),
            r#"["127.0.0.1"]"#,
            "tokens/ci.token",
            "",
        ),
    );
    let (run, result) = service.run(&["ci", "example", "--branch", "main", "--json"]);
    assert_eq!(run.code, 2, "{}", run.all());
    assert_eq!(result["code"], "redirect_refused", "{result}");
    assert_eq!(target_server.count(), 0);
}

#[test]
fn token_file_hygiene_refuses_bad_modes_symlinks_traversal_and_missing() {
    let fixture = Fixture::new();
    let server = FakeServer::start(|_m, _t| FakeResponse::json(200, json!({})));
    let service = Service::start_with_hosts(&fixture.repo, None, &["127.0.0.1"]);
    let state = service.state();

    // 0644 mode refused
    write_token(&state, "tokens/world.token", CANARY_TOKEN, 0o644);
    configure(
        &state,
        &fixture.repo,
        &ci_config(
            &server.base_url(),
            r#"["127.0.0.1"]"#,
            "tokens/world.token",
            "",
        ),
    );
    let (run, result) = service.run(&["ci", "example", "--branch", "main", "--json"]);
    assert_eq!(run.code, 2, "0644 should fail: {}", run.all());
    assert_eq!(result["code"], "token_error", "{result}");

    // symlink refused
    let outside = fixture.root.path().join("outside.token");
    fs::write(&outside, CANARY_TOKEN).unwrap();
    fs::set_permissions(&outside, fs::Permissions::from_mode(0o600)).unwrap();
    symlink(&outside, state.join("tokens/link.token")).unwrap();
    configure(
        &state,
        &fixture.repo,
        &ci_config(
            &server.base_url(),
            r#"["127.0.0.1"]"#,
            "tokens/link.token",
            "",
        ),
    );
    let (run, result) = service.run(&["ci", "example", "--branch", "main", "--json"]);
    assert_eq!(run.code, 2, "symlink should fail: {}", run.all());
    assert_eq!(result["code"], "token_error", "{result}");

    // symlinked parent dir refused
    let outside_dir = fixture.root.path().join("outside-dir");
    fs::create_dir(&outside_dir).unwrap();
    fs::write(outside_dir.join("ci.token"), CANARY_TOKEN).unwrap();
    fs::set_permissions(
        outside_dir.join("ci.token"),
        fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    symlink(&outside_dir, state.join("linked-dir")).unwrap();
    configure(
        &state,
        &fixture.repo,
        &ci_config(
            &server.base_url(),
            r#"["127.0.0.1"]"#,
            "linked-dir/ci.token",
            "",
        ),
    );
    let (run, result) = service.run(&["ci", "example", "--branch", "main", "--json"]);
    assert_eq!(
        run.code,
        2,
        "symlinked parent dir should fail: {}",
        run.all()
    );
    assert_eq!(result["code"], "token_error", "{result}");

    // path traversal refused
    configure(
        &state,
        &fixture.repo,
        &ci_config(&server.base_url(), r#"["127.0.0.1"]"#, "../secret", ""),
    );
    let (run, result) = service.run(&["ci", "example", "--branch", "main", "--json"]);
    assert_eq!(run.code, 2, "traversal should fail: {}", run.all());
    assert_eq!(result["code"], "token_error", "{result}");

    // absolute path refused
    configure(
        &state,
        &fixture.repo,
        &ci_config(
            &server.base_url(),
            r#"["127.0.0.1"]"#,
            outside.to_str().unwrap(),
            "",
        ),
    );
    let (run, result) = service.run(&["ci", "example", "--branch", "main", "--json"]);
    assert_eq!(run.code, 2, "absolute path should fail: {}", run.all());
    assert_eq!(result["code"], "token_error", "{result}");

    // missing file refused
    configure(
        &state,
        &fixture.repo,
        &ci_config(
            &server.base_url(),
            r#"["127.0.0.1"]"#,
            "tokens/missing.token",
            "",
        ),
    );
    let (run, result) = service.run(&["ci", "example", "--branch", "main", "--json"]);
    assert_eq!(run.code, 2, "missing file should fail: {}", run.all());
    assert_eq!(result["code"], "token_error", "{result}");

    // oversized (> 4 KiB) token file refused
    write_token(&state, "tokens/huge.token", &"a".repeat(4097), 0o600);
    configure(
        &state,
        &fixture.repo,
        &ci_config(
            &server.base_url(),
            r#"["127.0.0.1"]"#,
            "tokens/huge.token",
            "",
        ),
    );
    let (run, result) = service.run(&["ci", "example", "--branch", "main", "--json"]);
    assert_eq!(run.code, 2, "oversized file should fail: {}", run.all());
    assert_eq!(result["code"], "token_error", "{result}");

    assert_eq!(server.count(), 0, "server should receive 0 requests");
}

#[test]
fn token_never_leaks_on_error_echo_and_ai_actor_and_dry_run_make_zero_requests() {
    let fixture = Fixture::new();
    let server = FakeServer::start(|_m, _t| {
        FakeResponse::text(500, format!("upstream echoed token {CANARY_TOKEN}"))
    });
    let service = Service::start_with_hosts(&fixture.repo, None, &["127.0.0.1"]);
    write_token(&service.state(), "tokens/ci.token", CANARY_TOKEN, 0o600);
    configure(
        &service.state(),
        &fixture.repo,
        &ci_config(
            &server.base_url(),
            r#"["127.0.0.1"]"#,
            "tokens/ci.token",
            "",
        ),
    );

    // Dry run validates without connecting.
    let (run, dry) = service.run(&["ci", "example", "--branch", "main", "--dry-run", "--json"]);
    assert_eq!(run.code, 0, "{}", run.all());
    assert_eq!(dry["dry_run"], true);
    assert_eq!(dry["host"], "127.0.0.1");
    assert_eq!(dry["repository"], "acme/widget");
    assert_eq!(dry["branch"], "main");
    assert!(!run.all().contains(CANARY_TOKEN));
    assert_eq!(server.count(), 0);

    // AI actor refused before connecting.
    let ai = service.run_with_env(
        &["ci", "example", "--branch", "main", "--json"],
        &[("OXIDEPM_ACTOR", "ai:demo")],
    );
    assert_ne!(ai.code, 0, "AI actor must be refused: {}", ai.all());
    assert!(!ai.all().contains(CANARY_TOKEN));
    assert_eq!(server.count(), 0);

    // Server error echoing canary token must not leak token anywhere.
    let (err_run, _) = service.run(&["ci", "example", "--branch", "main", "--json"]);
    assert_eq!(err_run.code, 2, "{}", err_run.all());
    assert!(!err_run.all().contains(CANARY_TOKEN), "{}", err_run.all());
    assert!(!service.env.daemon_stderr().contains(CANARY_TOKEN));
    let audit_log = Paths::new(&service.env.home).audit_log();
    let audit_text = fs::read_to_string(&audit_log).unwrap_or_default();
    assert!(!audit_text.contains(CANARY_TOKEN), "{audit_text}");
}

#[test]
fn explicit_run_id_queries_specific_run_endpoint() {
    let fixture = Fixture::new();
    let server = FakeServer::start(|_m, target| match target {
        "/repos/acme/widget" => FakeResponse::json(
            200,
            json!({"permissions": {"pull": true, "push": false, "admin": false, "maintain": false}}),
        ),
        "/repos/acme/widget/actions/runs/4242" => FakeResponse::json(
            200,
            json!({
                "id": 4242,
                "status": "completed",
                "conclusion": "success",
                "head_branch": "release/v0.5"
            }),
        ),
        "/repos/acme/widget/actions/runs/4242/jobs?per_page=50" => FakeResponse::json(
            200,
            json!({
                "jobs": [{
                    "id": 10,
                    "name": "build",
                    "status": "completed",
                    "conclusion": "success",
                    "steps": []
                }]
            }),
        ),
        other => FakeResponse::text(404, format!("unexpected {other}")),
    });

    let service = Service::start_with_hosts(&fixture.repo, None, &["127.0.0.1"]);
    write_token(&service.state(), "tokens/ci.token", CANARY_TOKEN, 0o600);
    configure(
        &service.state(),
        &fixture.repo,
        &ci_config(
            &server.base_url(),
            r#"["127.0.0.1"]"#,
            "tokens/ci.token",
            "",
        ),
    );

    let (run, result) = service.run(&[
        "ci",
        "example",
        "--branch",
        "release/v0.5",
        "--run",
        "4242",
        "--json",
    ]);
    assert_eq!(run.code, 0, "{}", run.all());
    assert_eq!(result["run_id"], 4242);
    assert_eq!(result["conclusion"], "success");
    assert_eq!(result["failed_jobs"], json!([]));
    assert_eq!(result["failures"], json!([]));
    assert_eq!(result["truncated"], false);
    assert_eq!(result["untrusted_remote_text"], true);
    assert_eq!(result["alert_echo"], false);
}

#[test]
fn audit_note_format_has_zero_token_or_remote_text() {
    let fixture = Fixture::new();
    let server = FakeServer::start(|_m, target| match target {
        "/repos/acme/widget" => FakeResponse::json(
            200,
            json!({"permissions": {"pull": true, "push": false, "admin": false, "maintain": false}}),
        ),
        t if t.starts_with("/repos/acme/widget/actions/runs?branch=main") => FakeResponse::json(
            200,
            json!({
                "workflow_runs": [{
                    "id": 77,
                    "status": "completed",
                    "conclusion": "failure"
                }]
            }),
        ),
        "/repos/acme/widget/actions/runs/77/jobs?per_page=50" => FakeResponse::json(
            200,
            json!({
                "jobs": [{
                    "id": 78,
                    "name": "test-job",
                    "conclusion": "failure",
                    "steps": []
                }]
            }),
        ),
        "/repos/acme/widget/actions/jobs/78/logs" => {
            FakeResponse::text(200, format!("FAILED remote_secret_line {CANARY_TOKEN}\n"))
        }
        other => FakeResponse::text(404, format!("unexpected {other}")),
    });

    write_token(&fixture.state, "tokens/ci.token", CANARY_TOKEN, 0o600);
    configure(
        &fixture.state,
        &fixture.repo,
        &ci_config(
            &server.base_url(),
            r#"["127.0.0.1"]"#,
            "tokens/ci.token",
            "",
        ),
    );

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let human = ActorView {
        class: "human".into(),
        label: "cli".into(),
    };
    let outcome = rt.block_on(RepoCommands::new(&fixture.state).ci(
        &human,
        false,
        &["example", "--branch", "main"],
    ));
    assert!(outcome.result.is_ok(), "{:?}", outcome.result);
    assert_eq!(
        outcome.audit,
        "ci watch example branch=main conclusion=failure"
    );
    assert!(!outcome.audit.contains(CANARY_TOKEN));
    assert!(!outcome.audit.contains("remote_secret_line"));
}

#[test]
fn job_logs_redirect_degrades_gracefully_without_following_redirect() {
    let fixture = Fixture::new();
    let log_target = FakeServer::start(|_m, _t| FakeResponse::text(200, "FAILED should not fetch"));
    let redirect_location = format!("{}/signed-log-blob", log_target.base_url());
    let server = FakeServer::start(move |_method, target| {
        match target {
        "/repos/acme/widget" => FakeResponse::json(
            200,
            json!({"permissions": {"pull": true, "push": false, "admin": false, "maintain": false}}),
        )
        .with_header("X-OAuth-Scopes", "actions:read, metadata:read"),
        t if t.starts_with("/repos/acme/widget/actions/runs?branch=main") => FakeResponse::json(
            200,
            json!({
                "workflow_runs": [{
                    "id": 9101,
                    "status": "completed",
                    "conclusion": "failure"
                }]
            }),
        ),
        "/repos/acme/widget/actions/runs/9101/jobs?per_page=50" => FakeResponse::json(
            200,
            json!({
                "jobs": [{
                    "id": 601,
                    "name": "build-and-test",
                    "conclusion": "failure",
                    "steps": [
                        {"name": "Checkout", "conclusion": "success"},
                        {"name": "Run cargo test", "conclusion": "failure"}
                    ]
                }]
            }),
        ),
        "/repos/acme/widget/actions/jobs/601/logs" => {
            FakeResponse::text(302, "Found").with_header("Location", redirect_location.clone())
        }
        other => FakeResponse::text(404, format!("unexpected {other}")),
    }
    });

    write_token(&fixture.state, "tokens/ci.token", CANARY_TOKEN, 0o600);
    configure(
        &fixture.state,
        &fixture.repo,
        &ci_config(
            &server.base_url(),
            r#"["127.0.0.1"]"#,
            "tokens/ci.token",
            "",
        ),
    );

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let human = ActorView {
        class: "human".into(),
        label: "cli".into(),
    };
    let outcome = rt.block_on(RepoCommands::new(&fixture.state).ci(
        &human,
        false,
        &["example", "--branch", "main"],
    ));
    let value = outcome
        .result
        .expect("redirect on job logs should degrade cleanly");
    assert_eq!(value["status"], "completed");
    assert_eq!(value["conclusion"], "failure");
    assert_eq!(value["failed_jobs"], json!(["build-and-test"]));
    assert_eq!(value["failures"], json!(["step failed: Run cargo test"]));
    assert_eq!(value["logs_unavailable"], true);
    assert_eq!(value["logs_unavailable_reason"], "redirect_refused");
    assert_eq!(log_target.count(), 0, "redirect must never be followed");
}
