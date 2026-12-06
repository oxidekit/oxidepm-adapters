//! The embedded dashboard and its authentication boundary against the sandboxed adapter.

mod support;

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use support::*;

const ASSETS: [(&str, &str, &str); 3] = [
    ("/", "index.html", "text/html; charset=utf-8"),
    ("/assets/app.js", "app.js", "text/javascript; charset=utf-8"),
    ("/assets/app.css", "app.css", "text/css; charset=utf-8"),
];
const CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self' data:; connect-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

fn start() -> (Env, u16) {
    let port = free_port();
    let env = Env::new(port, "");
    assert!(
        wait_for(20, || listening(port)),
        "the adapter does not listen: {}\n{}",
        env.adapter_stderr(),
        env.daemon_stderr()
    );
    (env, port)
}

fn asset_path(file: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("src/assets")
        .join(file)
}

fn sources() -> impl Iterator<Item = (String, String)> {
    std::fs::read_dir(asset_path("")).unwrap().map(|entry| {
        let entry = entry.unwrap();
        let name = entry.file_name().into_string().unwrap();
        let source = std::fs::read_to_string(entry.path())
            .unwrap_or_else(|error| panic!("could not read {name}: {error}"));
        (name, source)
    })
}

#[test]
fn the_shell_is_served_with_the_exact_security_headers() {
    let (_env, port) = start();
    for (path, _, _) in ASSETS {
        let reply = api_with(port, "GET", path, &[], "");
        assert_eq!(reply.status, 200, "{path}: {}", reply.body);
        for (header, value) in [
            ("content-security-policy", CSP),
            ("x-frame-options", "DENY"),
            ("referrer-policy", "no-referrer"),
            ("cross-origin-opener-policy", "same-origin"),
            ("cache-control", "no-store"),
            ("x-content-type-options", "nosniff"),
        ] {
            assert_eq!(reply.header(header), Some(value), "{path}: {header}");
        }
        assert!(reply.header("set-cookie").is_none(), "{path}");
    }
}

#[test]
fn the_shell_needs_the_right_host() {
    let (_env, port) = start();
    let addr = format!("127.0.0.1:{port}");
    let wrong_host = format!("unlisted.example:{port}");
    for (path, _, _) in ASSETS {
        for host in [None, Some(wrong_host.as_str())] {
            let reply = request_with(&addr, "GET", path, host, &[], "").unwrap();
            assert_eq!(reply.status, 403, "{path}, Host {host:?}: {}", reply.body);
        }
    }
}

#[test]
fn the_shell_needs_no_key_but_every_api_route_still_does() {
    let (_env, port) = start();
    let reads = GET_ROUTES
        .into_iter()
        .chain(ASSETS.map(|(path, _, _)| (path, 200)))
        .map(|(path, status)| ("GET", path, status));
    let writes = [
        ("POST", "/api/processes", 401),
        ("DELETE", "/api/processes/example", 401),
        ("POST", "/api/processes/example/stop", 401),
        ("POST", "/api/processes/example/restart", 401),
        ("POST", "/api/save", 401),
        ("POST", "/api/resurrect", 401),
        ("POST", "/api/confirm", 401),
        ("POST", "/api/questions/example/answer", 401),
        ("POST", "/api/questions/example/accept-default", 401),
    ];
    let other_requests = ["/api/health", "/", "/assets/app.js", "/assets/app.css"]
        .into_iter()
        .flat_map(|path| [("HEAD", path, 401), ("POST", path, 401)])
        .chain([
            ("GET", "/assets/missing.js", 401),
            ("GET", "/api/health/", 401),
            ("GET", "/missing", 401),
        ]);
    for (method, path, status) in reads.chain(writes).chain(other_requests) {
        let reply = api_with(port, method, path, &[], "");
        assert_eq!(reply.status, status, "{method} {path}: {}", reply.body);
    }
    assert!(matches!(Ws::connect(port, &[]), Err(WsError::Refused(401))));
    assert_eq!(api(port, "GET", "/assets/missing.js", "").status, 404);
}

#[test]
fn a_post_without_a_key_is_still_401_even_with_a_same_origin_header() {
    let (_env, port) = start();
    let origin = format!("http://127.0.0.1:{port}");
    for path in ["/api/save", "/api/confirm"] {
        let reply = api_with(port, "POST", path, &[("Origin", &origin)], "");
        assert_eq!(reply.status, 401, "{path}: {}", reply.body);
    }
}

#[test]
fn assets_have_the_right_types_and_are_not_cached() {
    let (_env, port) = start();
    for (path, file, content_type) in ASSETS {
        let reply = api_with(port, "GET", path, &[], "");
        assert_eq!(reply.status, 200, "{path}");
        assert_eq!(reply.header("content-type"), Some(content_type), "{path}");
        assert_eq!(reply.header("cache-control"), Some("no-store"), "{path}");
        let source = std::fs::read_to_string(asset_path(file)).unwrap();
        let expected = if file == "app.js" {
            let models = std::fs::read_to_string(asset_path("source-panels.js")).unwrap();
            format!("{models}\n{source}")
        } else {
            source
        };
        assert_eq!(reply.body, expected);
    }
}

#[test]
fn the_page_makes_no_external_requests_by_source_scan() {
    for (file, source) in sources() {
        let lower = source.to_ascii_lowercase();
        for scheme in ["http://", "https://", "ws://", "wss://"] {
            assert!(!lower.contains(scheme), "{file}: {scheme}");
        }
        for network_reference in ["=\"//", "='//", "url(//", "@import"] {
            assert!(
                !lower.contains(network_reference),
                "{file}: {network_reference}"
            );
        }
    }
}

#[test]
fn no_dangerous_sinks_in_the_assets() {
    for (file, source) in sources() {
        let lower = source.to_ascii_lowercase();
        let compact: String = lower.chars().filter(|c| !c.is_ascii_whitespace()).collect();
        for sink in [
            "innerhtml",
            "outerhtml",
            "insertadjacenthtml",
            "document.write",
            "eval(",
            "newfunction(",
            "javascript:",
            "setattribute(\"style\"",
            "setattribute('style'",
        ] {
            assert!(!compact.contains(sink), "{file}: {sink}");
        }
        for quote in ['\'', '"'] {
            for attribute in compact.split(&format!("setattribute({quote}")).skip(1) {
                assert!(!attribute.starts_with("on"), "{file}: {attribute}");
            }
        }
        if file == "index.html" {
            for tag in lower.split('<').skip(1).filter_map(|s| s.split_once('>')) {
                let (tag, _) = tag;
                let mut words = tag.split_ascii_whitespace();
                let element = words.next().unwrap_or_default();
                let attributes: Vec<_> = words.collect();
                if element == "script" {
                    assert!(
                        attributes.contains(&"src=\"/assets/app.js\""),
                        "script must load the local asset"
                    );
                }
                for (index, part) in attributes.iter().enumerate() {
                    let name = match part.split_once('=') {
                        Some((name, _)) => name,
                        None if attributes
                            .get(index + 1)
                            .is_some_and(|s| s.starts_with('=')) =>
                        {
                            part
                        }
                        None => continue,
                    };
                    assert_ne!(name, "style", "inline style: {tag}");
                    assert!(
                        !name.strip_prefix("on").is_some_and(|rest| {
                            !rest.is_empty() && rest.bytes().all(|c| c.is_ascii_lowercase())
                        }),
                        "inline event handler: {tag}"
                    );
                }
            }
        }
    }
}

#[test]
fn total_size_is_under_150_kib() {
    let bytes: usize = sources().map(|(_, source)| source.len()).sum();
    assert!(bytes <= 150 * 1024, "{bytes} bytes");
}

#[test]
fn node_accepts_the_dashboard_script() {
    match Command::new("node")
        .args(["--check"])
        .arg(asset_path("app.js"))
        .stdin(Stdio::null())
        .output()
    {
        Ok(result) => assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            eprintln!("skipping dashboard syntax check: node is not on PATH");
        }
        Err(error) => panic!("could not run node: {error}"),
    }
}

#[test]
fn the_assets_still_pass_the_sink_and_size_scans() {
    no_dangerous_sinks_in_the_assets();
    the_page_makes_no_external_requests_by_source_scan();
    total_size_is_under_150_kib();
}

#[test]
fn a_lane_name_with_markup_is_text_only() {
    let (env, port) = start();
    let name = "<img src=x onerror=alert(1)>";
    support::inbox::write_source(
        &env,
        "lanes/display-name.json",
        serde_json::json!({"schema": 1, "name": name}).to_string(),
    );
    let data = support::inbox::get(port, "/api/lanes");
    assert_eq!(data["lanes"][0]["name"], name);
}
