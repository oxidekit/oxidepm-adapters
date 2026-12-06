//! Exercise the embedded dashboard in headless Chromium against the sandboxed adapter.

mod support;

use std::fs::{self, File};
use std::io::{Seek, Write};
use std::net::TcpStream;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant, SystemTime};

use serde_json::{json, Value};
use support::inbox::{get, question, source_path, start_web, write_lines, write_source, NEW, OLD};
use support::{Env, KEY};
use tungstenite::{Message, WebSocket};

const MARKUP: &str = "<img src=x onerror=alert(1)>";
const LIVE_LIMIT: Duration = Duration::from_secs(2);

fn find_chromium() -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    ["chromium", "chromium-browser", "google-chrome"]
        .into_iter()
        .flat_map(|name| std::env::split_paths(&path).map(move |dir| dir.join(name)))
        .find(|path| {
            path.metadata()
                .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        })
}

struct Browser(Child);

impl Browser {
    fn start(exe: &Path, home: &Path) -> (Self, String) {
        let profile = tempfile::tempdir_in(home).expect("create a fresh browser profile");
        let log = profile.path().join("chromium.stderr");
        let profile = profile.keep();
        let child = Command::new(exe)
            .args([
                "--headless=new",
                // The page under test is the local dashboard in a throwaway profile. Hosts that
                // block unprivileged user namespaces (Ubuntu 23.10 and later) cannot start
                // Chromium's own sandbox, and that sandbox is not what this test checks.
                "--no-sandbox",
                "--disable-gpu",
                "--disable-background-networking",
                "--no-first-run",
                "--remote-debugging-port=0",
            ])
            .arg(format!("--user-data-dir={}", profile.display()))
            .arg("about:blank")
            .env("HOME", &profile)
            .env("XDG_CONFIG_HOME", &profile)
            .env("XDG_CACHE_HOME", &profile)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(File::create(&log).unwrap())
            .spawn()
            .expect("start Chromium");
        let mut browser = Self(child);
        // A cold Chromium on a busy machine can take well over 15 s to open DevTools.
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let stderr = fs::read_to_string(&log).unwrap();
            if let Some(endpoint) = stderr.lines().find_map(|line| {
                line.strip_prefix("DevTools listening on ")
                    .filter(|url| url.starts_with("ws://127.0.0.1:"))
            }) {
                return (browser, endpoint.to_owned());
            }
            assert!(
                browser.0.try_wait().unwrap().is_none() && Instant::now() < deadline,
                "Chromium did not start DevTools:\n{stderr}"
            );
            std::thread::sleep(Duration::from_millis(25));
        }
    }
}

impl Drop for Browser {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(None)) {
            let _ = nix::sys::signal::kill(
                nix::unistd::Pid::from_raw(self.0.id() as i32),
                nix::sys::signal::Signal::SIGTERM,
            );
            if !support::wait_for(5, || matches!(self.0.try_wait(), Ok(Some(_)))) {
                let _ = self.0.kill();
            }
        }
        let _ = self.0.wait();
    }
}

#[derive(Debug)]
struct Request {
    method: String,
    url: String,
}

struct DevTools {
    socket: WebSocket<TcpStream>,
    next_id: u64,
    session: Option<String>,
    requests: Vec<Request>,
    errors: Vec<Value>,
}

impl DevTools {
    fn attach(endpoint: &str) -> Self {
        let (addr, _) = endpoint
            .strip_prefix("ws://")
            .unwrap()
            .split_once('/')
            .unwrap();
        let stream = TcpStream::connect(addr).expect("connect to Chromium DevTools");
        stream
            .set_read_timeout(Some(Duration::from_secs(30)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(30)))
            .unwrap();
        // Generous socket timeouts: a busy CI machine can stall the handshake and replies for
        // many seconds. The live-update limit the test checks is separate and stays tight.
        let (socket, _) = tungstenite::client(endpoint, stream).expect("DevTools handshake");
        let mut tools = Self {
            socket,
            next_id: 0,
            session: None,
            requests: Vec::new(),
            errors: Vec::new(),
        };
        let targets = tools.call("Target.getTargets", json!({}));
        let target = targets["targetInfos"]
            .as_array()
            .unwrap()
            .iter()
            .find(|target| target["type"] == "page" && target["url"] == "about:blank")
            .expect("the blank page");
        let attached = tools.call(
            "Target.attachToTarget",
            json!({
                "targetId": target["targetId"], "flatten": true
            }),
        );
        tools.session = Some(attached["sessionId"].as_str().unwrap().to_owned());
        for domain in ["Page", "Log", "Runtime", "Network"] {
            tools.call(&format!("{domain}.enable"), json!({}));
        }
        tools
    }

    fn call(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let mut call = json!({"id": self.next_id, "method": method, "params": params});
        if let Some(session) = &self.session {
            call["sessionId"] = json!(session);
        }
        self.socket.send(Message::Text(call.to_string())).unwrap();
        // A busy machine can take longer than one socket read timeout to answer: a timed-out
        // read only means "nothing yet" until the deadline passes.
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            assert!(
                Instant::now() < deadline,
                "no DevTools response to {method}"
            );
            let message = match self.socket.read() {
                Ok(message) => message,
                Err(tungstenite::Error::Io(err))
                    if matches!(
                        err.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    continue
                }
                Err(err) => panic!("{method}: {err}"),
            };
            let Message::Text(text) = message else {
                continue;
            };
            let event: Value = serde_json::from_str(&text).unwrap();
            if event["id"] == self.next_id {
                assert!(event.get("error").is_none(), "{method}: {}", event["error"]);
                return event["result"].clone();
            }
            self.record(event);
        }
    }

    fn record(&mut self, event: Value) {
        let params = &event["params"];
        match event["method"].as_str().unwrap_or_default() {
            "Network.requestWillBeSent" => self.requests.push(Request {
                method: params["request"]["method"].as_str().unwrap().into(),
                url: params["request"]["url"].as_str().unwrap().into(),
            }),
            "Network.webSocketCreated" => self.requests.push(Request {
                method: "WS".into(),
                url: params["url"].as_str().unwrap().into(),
            }),
            "Log.entryAdded" if params["entry"]["level"] == "error" => self.errors.push(event),
            "Runtime.exceptionThrown" => self.errors.push(event),
            "Runtime.consoleAPICalled"
                if params["type"] == "error" || params["type"] == "assert" =>
            {
                self.errors.push(event);
            }
            _ => {}
        }
    }

    fn eval(&mut self, expression: &str) -> Value {
        let result = self.call(
            "Runtime.evaluate",
            json!({
                "expression": expression, "returnByValue": true,
            }),
        );
        assert!(
            result.get("exceptionDetails").is_none(),
            "{expression}: {result}"
        );
        result["result"]["value"].clone()
    }

    fn wait_until(&mut self, deadline: Instant, expression: &str) {
        loop {
            let result = self.eval(expression);
            let now = Instant::now();
            if result == true && now <= deadline {
                return;
            }
            assert!(now < deadline, "timed out waiting for {expression}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn wait_for(&mut self, expression: &str) {
        self.wait_until(Instant::now() + Duration::from_secs(15), expression);
    }

    fn viewport(&mut self, width: u32) {
        self.call(
            "Emulation.setDeviceMetricsOverride",
            json!({
                "width": width, "height": 800, "deviceScaleFactor": 1, "mobile": false
            }),
        );
    }

    fn screenshot(&mut self, path: &Path) {
        let result = self.call("Page.captureScreenshot", json!({"format": "png"}));
        let mut encoded = tempfile::tempfile().unwrap();
        encoded
            .write_all(result["data"].as_str().unwrap().as_bytes())
            .unwrap();
        encoded.rewind().unwrap();
        let written = Command::new("base64")
            .arg("--decode")
            .stdin(encoded)
            .stdout(File::create(path).unwrap())
            .status()
            .expect("run base64");
        assert!(written.success(), "could not save {}", path.display());
        eprintln!("Dashboard screenshot saved to {}", path.display());
    }
}

fn seed(env: &Env) {
    let file = write_source(
        env,
        "lanes/one.json",
        json!({
            "schema": 1, "name": "browser-one", "wait_reason": "Waiting for capacity",
            "waits_on": ["browser-two"], "brief_link": "briefs/verify-build.md",
            "last_commit": {"hash":"f9e8d7c", "subject":"Verify release output", "at":OLD},
            "verdict": {"state":"pass", "link":"reports/verify-build.md"}
        })
        .to_string(),
    );
    file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000))
        .unwrap();
    write_source(
        env,
        "lanes/two.json",
        json!({
            "schema": 1, "name": "browser-two", "waits_on": ["browser-one"]
        })
        .to_string(),
    );
    write_source(
        env,
        "lanes/display-name.json",
        json!({
            "schema": 1, "name": MARKUP, "state": "waiting"
        })
        .to_string(),
    );
    write_source(
        env,
        "machine.json",
        json!({
            "schema_version": 2, "state": "ok",
            "metrics": {
                "load_1m": {"value": 1.25, "level": "ok", "availability": "available",
                    "sampler_stale": false, "reason": "below threshold"},
                "ram_percent": {"value": 68, "level": "warn", "availability": "available",
                    "sampler_stale": false, "reason": "high usage (warn enter >= 65)"}
            },
            "slots": {"build": 4}, "slot_reasons": []
        })
        .to_string(),
    );
    let mut approval = question("deploy", NEW);
    approval["kind"] = json!("approval");
    approval["text"] = json!("Approve deploy?");
    let mut expired = question("expired", OLD);
    expired["text"] = json!("Use the saved default?");
    let mut free_text = question("notes", NEW);
    free_text["text"] = json!("Any build notes?");
    free_text["allow_text"] = json!(true);
    free_text["options"] = json!([]);
    write_lines(
        env,
        "questions.jsonl",
        &[question("build", NEW), approval, expired, free_text],
    );
}

#[test]
fn the_dashboard_shows_live_lanes_and_records_one_confirmed_answer() {
    let Some(exe) = find_chromium() else {
        assert_ne!(
            std::env::var("OXIDEPM_REQUIRE_BROWSER").as_deref(),
            Ok("1"),
            "Chromium is required but no supported executable is on PATH"
        );
        eprintln!("SKIPPED: Chromium is unavailable");
        return;
    };
    let (env, port) = start_web("");
    seed(&env);
    for (name, script) in [
        (
            "browser-one",
            r"printf '\033[31mDashboard log line\033[0m\n'; exec sleep 120",
        ),
        ("browser-two", "exec sleep 120"),
    ] {
        let started = env.start_app(name, script, false);
        assert_eq!(started["type"], "started", "{started}");
        env.wait_running(name);
    }
    let (_browser, endpoint) = Browser::start(&exe, env.dir.path());
    let mut tools = DevTools::attach(&endpoint);
    let origin = format!("http://127.0.0.1:{port}");
    tools.viewport(390);
    // Hold the first lane response past the live-update budget. The two existing lanes
    // still come from the real API, even when initial rendering takes longer.
    tools.call(
        "Page.addScriptToEvaluateOnNewDocument",
        json!({"source": format!(r"
            (() => {{
                const fetch = window.fetch.bind(window);
                let first = true;
                window.fetch = async (url, options) => {{
                    const response = fetch(url, options);
                    if (first && url === '/api/lanes') {{
                        first = false;
                        await new Promise(resolve => setTimeout(resolve, {}));
                    }}
                    return response;
                }};
            }})();
        ", (LIVE_LIMIT + Duration::from_millis(500)).as_millis())}),
    );
    let navigation = tools.call(
        "Page.navigate",
        json!({"url": format!("{origin}/#key={KEY}")}),
    );
    assert!(navigation.get("errorText").is_none(), "{navigation}");
    tools.wait_for(
        r"['browser-one', 'browser-two'].every(name =>
            Array.from(document.querySelectorAll('#lanes .lane-name')).some(button => button.textContent === name))",
    );
    tools.wait_for("document.getElementById('connection').textContent === 'Live'");
    // Let the hello refresh finish so the new lane must be picked up by its own event.
    tools.wait_for("performance.getEntriesByName(location.origin + '/api/lanes').length >= 2");
    let deadline = Instant::now() + LIVE_LIMIT;
    let started = env.start_app("browser-three", "exec sleep 120", false);
    assert_eq!(started["type"], "started", "{started}");
    tools.wait_until(
        deadline,
        "document.body.innerText.includes('browser-three')",
    );
    assert_eq!(tools.eval("Array.from(document.querySelectorAll('#lanes .badge')).some(b => b.textContent === 'pass')"), true);
    assert_eq!(
        tools.eval(&format!(
            "document.body.innerText.includes({}) && !document.querySelector('img')",
            json!(MARKUP)
        )),
        true
    );
    assert_eq!(
        tools.eval("document.title.includes('1 waiting or failed')"),
        true
    );

    tools.eval("Array.from(document.querySelectorAll('#lanes button')).find(b => b.textContent === 'browser-one')?.click()");
    tools.wait_for("document.body.innerText.includes('Dashboard log line')");
    let detail = tools.eval("document.querySelector('#lane-detail').innerText");
    let detail = detail.as_str().unwrap();
    for expected in [
        "Waiting for capacity",
        "reports/verify-build.md",
        "briefs/verify-build.md",
        "f9e8d7c",
        "Verify release output",
        "Committed at",
        "Waits on",
        "Waited on by",
        "browser-two",
        "Processes",
        "CPU",
        "RAM",
        "Stale file",
    ] {
        assert!(
            detail.contains(expected),
            "lane detail missing {expected}: {detail}"
        );
    }
    assert!(detail.find("Waiting for capacity").unwrap() < detail.find("Result").unwrap());
    assert!(
        !detail.contains('\x1b') && !detail.contains("[31m"),
        "{detail}"
    );
    assert_eq!(
        tools.eval(r"stripAnsi('a\x1b[31mb\x1b[0m\x1b]0;title\x07c\x9b2K')"),
        "abc"
    );
    assert_eq!(
        tools.eval("innerWidth === 390 && document.documentElement.scrollWidth <= innerWidth"),
        true,
        "lane detail overflows"
    );
    tools.eval("document.querySelector('#lane-detail [aria-label=\"Refresh lane logs\"]').click()");
    tools.wait_for("document.getElementById('refresh-lane-logs').getAttribute('aria-disabled') === 'false' && document.body.innerText.includes('Dashboard log line')");
    let log_reads: Vec<_> = tools
        .requests
        .iter()
        .filter(|request| request.url.contains("/logs?"))
        .collect();
    assert_eq!(log_reads.len(), 2, "{log_reads:?}");
    assert!(log_reads
        .iter()
        .all(|request| request.method == "GET" && request.url.ends_with("/logs?lines=100")));
    tools.eval("document.getElementById('back-to-lanes').click()");
    tools.eval("location.hash = 'lane=999999'");
    tools.wait_for("document.body.innerText.includes('Lane not found.')");
    tools.eval("document.getElementById('back-to-lanes').click()");

    let shots = std::env::var_os("OXIDEPM_BROWSER_SHOTS_DIR").map(PathBuf::from);
    if let Some(shots) = &shots {
        fs::create_dir_all(shots).unwrap();
    }
    for (tab, message) in [
        ("roadmap", "No roadmap data."),
        (
            "presence",
            "No presence data. A presence source is not configured.",
        ),
    ] {
        tools.eval(&format!("document.getElementById('tab-{tab}').click()"));
        tools.wait_for(&format!(
            "document.querySelector('#{tab}').innerText.includes({})",
            json!(message)
        ));
    }
    write_source(&env, "roadmap-release.json", "{}");
    tools.eval("document.getElementById('tab-roadmap').click()");
    tools.wait_for(
        "document.querySelector('#roadmap').innerText.includes('Roadmap data is unavailable.')",
    );
    write_source(
        &env,
        "presence.json",
        include_str!("fixtures/presence.json"),
    );
    tools.eval("document.getElementById('tab-presence').click()");
    tools.wait_for("document.querySelector('#presence').innerText.includes('compile-worker')");
    write_source(
        &env,
        "roadmap-release.json",
        include_str!("../../ledger/tests/golden/export-json.json"),
    );
    for (tab, texts) in [
        (
            "roadmap",
            [
                "Publish the packages",
                "redrawn: 71% to 43%: The scope was redrawn",
                "refs:release-1.0",
            ],
        ),
        ("presence", ["build-host", "compile-worker", "Stuck"]),
    ] {
        tools.eval(&format!("document.getElementById('tab-{tab}').click()"));
        tools.wait_for(&format!(
            "{}.every(text => document.querySelector('#{tab}').innerText.includes(text))",
            json!(texts)
        ));
        assert_eq!(
            tools.eval("innerWidth === 390 && document.documentElement.scrollWidth <= innerWidth"),
            true,
            "{tab} overflows"
        );
    }
    for (tab, ready) in [
        ("lanes", "document.body.innerText.includes('browser-three')"),
        ("machine", "document.body.innerText.includes('load_1m')"),
        (
            "questions",
            "document.body.innerText.includes('Which build?')",
        ),
    ] {
        tools.eval(&format!("document.getElementById('tab-{tab}').click()"));
        tools.wait_for(ready);
        for width in [390, 1280] {
            tools.viewport(width);
            if width == 390 {
                assert_eq!(
                    tools.eval(
                        "innerWidth === 390 && document.documentElement.scrollWidth <= innerWidth"
                    ),
                    true,
                    "{tab} overflows"
                );
            }
            if let Some(shots) = &shots {
                tools.screenshot(&shots.join(format!("{tab}-{width}x800.png")));
            }
        }
    }

    assert_eq!(tools.eval(r"Array.from(document.querySelectorAll('#questions article')).every(card => {
        const text = card.innerText;
        const defaultButton = Array.from(card.querySelectorAll('button')).find(b => b.textContent === 'Accept default');
        if (text.includes('Approve deploy?')) return !card.querySelector('button, input, textarea')
            && text.includes('Use oxidepm approvals in a terminal to decide this request.')
            && card.querySelector('code').textContent === 'oxidepm approvals approve deploy';
        if (text.includes('Use the saved default?')) return defaultButton && !defaultButton.disabled;
        if (text.includes('Any build notes?')) return !!card.querySelector('input, textarea');
        return defaultButton?.disabled && !card.querySelector('input, textarea');
    })"), true);
    tools.eval(r"(() => {
        const button = Array.from(document.querySelectorAll('#questions button')).find(b => b.textContent === 'release' && b.closest('article').innerText.includes('Which build?'));
        button.click();
        button.click();
    })()");
    tools.wait_for("document.body.innerText.includes('Answer recorded.') && document.body.innerText.includes('human:web')");
    let inbox = get(port, "/api/questions");
    let row = inbox["data"]["questions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == "build")
        .unwrap();
    assert_eq!(row["status"], "answered", "{row}");
    assert_eq!(row["answer"], "release", "{row}");
    let answers = fs::read_to_string(source_path(&env, "answers.jsonl")).unwrap();
    assert_eq!(answers.lines().count(), 1);
    assert_eq!(
        serde_json::from_str::<Value>(&answers).unwrap()["actor"],
        "human:web"
    );

    let posts: Vec<_> = tools
        .requests
        .iter()
        .filter(|request| request.method == "POST")
        .map(|request| request.url.as_str())
        .collect();
    assert_eq!(
        posts,
        [
            format!("{origin}/api/confirm"),
            format!("{origin}/api/questions/build/answer")
        ]
    );
    let ws = format!("ws://127.0.0.1:{port}");
    assert!(tools
        .requests
        .iter()
        .any(|request| request.url == format!("{ws}/ws")));
    assert!(
        tools
            .requests
            .iter()
            .all(|request| [&origin, &ws].iter().any(|allowed| request
                .url
                .strip_prefix(allowed.as_str())
                .is_some_and(|rest| rest.starts_with('/')))),
        "unexpected network request: {:?}",
        tools.requests
    );
    assert!(
        tools.errors.is_empty(),
        "browser errors: {:?}",
        tools.errors
    );
}
