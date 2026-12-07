//! Real-daemon integration test harness for the `mcp` adapter.
//!
//! Builds the sibling `oxidepm` core binaries once per test run, launches an isolated
//! `oxidepmd` in a private home, packages `oxidepm-mcp` + `manifest.json` into a `.tar.gz`,
//! imports it by pinned SHA-256, enables it with `--yes`, and spawns `oxidepm mcp` over
//! piped stdin/stdout for both human and `OXIDEPM_ACTOR=ai:*` callers.

#![allow(dead_code)]

use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

pub const ADAPTER: &str = "mcp";

pub fn hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

pub fn wait_for(secs: u64, mut f: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(secs);
    loop {
        if f() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

struct CoreBins {
    daemon: PathBuf,
    cli: PathBuf,
}

fn core_dir() -> PathBuf {
    std::env::var_os("OXIDEPM_CORE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("../../oxidepm"))
}

fn core_bins() -> &'static CoreBins {
    static BINS: OnceLock<CoreBins> = OnceLock::new();
    BINS.get_or_init(|| {
        let core = core_dir();
        let target = std::env::var_os("OXIDEPM_CORE_TARGET_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| core.join("target"));
        let output = Command::new(env!("CARGO"))
            .args([
                "build",
                "-p",
                "oxidepmd",
                "-p",
                "oxidepm",
                "-p",
                "oxidepm-sandbox",
                "--offline",
                "--quiet",
            ])
            .current_dir(&core)
            .env("CARGO_TARGET_DIR", &target)
            .output()
            .expect("run cargo to build core binaries");
        assert!(
            output.status.success(),
            "building core failed:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let debug = target.join("debug");
        CoreBins {
            daemon: debug.join("oxidepmd"),
            cli: debug.join("oxidepm"),
        }
    })
}

pub struct Package {
    pub archive: Vec<u8>,
    pub archive_sha: String,
    pub fingerprint: String,
}

pub fn manifest_text() -> String {
    std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("manifest.json"))
        .expect("read manifest.json")
}

pub fn package() -> Package {
    let manifest = manifest_text();
    let exec = std::fs::read(env!("CARGO_BIN_EXE_oxidepm-mcp")).expect("read oxidepm-mcp binary");
    let mut builder = tar::Builder::new(flate2::write::GzEncoder::new(
        Vec::new(),
        flate2::Compression::fast(),
    ));
    for (name, data, mode) in [
        ("manifest.json", manifest.as_bytes(), 0o644),
        ("oxidepm-mcp", exec.as_slice(), 0o755),
    ] {
        let mut header = tar::Header::new_gnu();
        header.set_size(data.len() as u64);
        header.set_mode(mode);
        header.set_entry_type(tar::EntryType::Regular);
        builder.append_data(&mut header, name, data).unwrap();
    }
    let archive = builder.into_inner().unwrap().finish().unwrap();
    let fingerprint = oxidepm_adapter_proto::Manifest::parse(manifest.as_bytes())
        .expect("manifest is valid")
        .fingerprint(&hex(&exec));
    Package {
        archive_sha: hex(&archive),
        archive,
        fingerprint,
    }
}

pub struct Run {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl Run {
    pub fn all(&self) -> String {
        format!("{}{}", self.stdout, self.stderr)
    }
}

pub struct Env {
    pub dir: tempfile::TempDir,
    pub home: PathBuf,
    daemon: Option<Child>,
    pub fingerprint: String,
    pub allow_unenforced: bool,
}

impl Env {
    pub fn new() -> Env {
        let mut env = Env::bare();
        env.install();
        env
    }

    pub fn bare() -> Env {
        let bins = core_bins();
        let dir = tempfile::tempdir().expect("tempdir");
        let home = dir.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let stderr = std::fs::File::create(home.join("daemon-test.stderr")).unwrap();
        let child = Command::new(&bins.daemon)
            .env_clear()
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .envs(
                std::env::var_os("OXIDEPM_TEST_LANDLOCK_ABI")
                    .map(|abi| ("OXIDEPM_TEST_LANDLOCK_ABI", abi)),
            )
            .env("OXIDEPM_HOME", &home)
            .env("HOME", &home)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(stderr)
            .spawn()
            .expect("spawn oxidepmd");
        std::fs::create_dir_all(dir.path().join("project")).unwrap();
        let env = Env {
            dir,
            home,
            daemon: Some(child),
            fingerprint: String::new(),
            allow_unenforced: false,
        };
        let socket = env.home.join("daemon.sock");
        assert!(
            wait_for(20, || UnixStream::connect(&socket).is_ok()),
            "daemon did not start: {}",
            env.daemon_stderr()
        );
        env
    }

    pub fn project(&self) -> PathBuf {
        std::fs::canonicalize(self.dir.path().join("project")).unwrap()
    }

    pub fn daemon_stderr(&self) -> String {
        std::fs::read_to_string(self.home.join("daemon-test.stderr")).unwrap_or_default()
    }

    /// Package `mcp`, import by pinned SHA-256, and enable with `--yes` (proving pure-class).
    pub fn install(&mut self) {
        let pkg = package();
        self.fingerprint = pkg.fingerprint.clone();
        let file = self.dir.path().join("mcp.tar.gz");
        std::fs::write(&file, &pkg.archive).unwrap();
        let imported = self.cli(&[
            "adapter",
            "import",
            file.to_str().unwrap(),
            "--sha256",
            &pkg.archive_sha,
        ]);
        assert_eq!(imported.code, 0, "import failed:\n{}", imported.all());

        let status = self.rpc(json!({ "type": "daemon_status" }));
        let unix_enforced = status["sandbox"]["landlock_unix_connect"]
            .as_bool()
            .unwrap_or(false);
        if std::env::var("OXIDEPM_TEST_LANDLOCK_ABI").as_deref() == Ok("8") {
            assert!(
                !unix_enforced,
                "expected ABI 8 without unix_connect: {status}"
            );
        }

        let enabled = self.cli(&["adapter", "enable", ADAPTER, "--yes"]);
        if unix_enforced {
            assert_eq!(
                enabled.code,
                0,
                "enable --yes failed:\n{}\n{}",
                enabled.all(),
                self.daemon_stderr()
            );
            self.allow_unenforced = false;
        } else {
            // Without pathname Unix socket enforcement (e.g. Landlock ABI 8), `requires_enforcement`
            // must fail closed until the operator explicitly passes `--allow-unenforced`.
            assert_ne!(
                enabled.code,
                0,
                "expected enable --yes to fail closed without network enforcement:\n{}",
                enabled.all()
            );
            assert!(
                enabled
                    .all()
                    .contains("requires the sandbox to enforce network"),
                "unexpected enable refusal:\n{}",
                enabled.all()
            );
            let retry = self.cli(&["adapter", "enable", ADAPTER, "--yes", "--allow-unenforced"]);
            assert_eq!(
                retry.code,
                0,
                "enable --yes --allow-unenforced failed:\n{}\n{}",
                retry.all(),
                self.daemon_stderr()
            );
            self.allow_unenforced = true;
        }
        assert!(
            self.wait_adapter_state("stopped") || self.wait_adapter_state("ready"),
            "adapter is not enabled: {}\n{}",
            self.adapter_info(),
            self.daemon_stderr()
        );
    }

    pub fn cli_command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(&core_bins().cli);
        cmd.args(args)
            .env_clear()
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .env("HOME", &self.home)
            .env("OXIDEPM_HOME", &self.home)
            .current_dir(self.project());
        cmd
    }

    pub fn cli(&self, args: &[&str]) -> Run {
        let out = self
            .cli_command(args)
            .stdin(Stdio::null())
            .output()
            .expect("run oxidepm CLI");
        Run {
            code: out.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&out.stdout).to_string(),
            stderr: String::from_utf8_lossy(&out.stderr).to_string(),
        }
    }

    pub fn adapter_info(&self) -> Value {
        let run = self.cli(&["--json", "adapter", "info", ADAPTER]);
        serde_json::from_str(&run.stdout).unwrap_or_else(|_| json!({ "unparsable": run.all() }))
    }

    pub fn wait_adapter_state(&self, state: &str) -> bool {
        wait_for(30, || self.adapter_info()["state"] == state)
    }

    pub fn rpc(&self, request: Value) -> Value {
        let mut stream = UnixStream::connect(self.home.join("daemon.sock")).expect("connect");
        stream
            .set_read_timeout(Some(Duration::from_secs(60)))
            .unwrap();
        let envelope = json!({ "protocol": 2, "request_id": "t-1", "request": request });
        writeln!(stream, "{envelope}").unwrap();
        let mut line = String::new();
        BufReader::new(stream)
            .read_line(&mut line)
            .expect("read daemon reply");
        let reply: Value = serde_json::from_str(&line).expect("JSON reply");
        reply["response"].clone()
    }

    pub fn start_app_with_env(
        &self,
        name: &str,
        script: &str,
        env_vars: &[(&str, &str)],
        tags: &[&str],
    ) -> Value {
        let mut spec = oxidepm_core::AppSpec::new(
            name.into(),
            oxidepm_core::Runtime::CMD,
            "sh".into(),
            self.project(),
        );
        spec.args = vec!["-c".into(), script.into()];
        spec.restart_policy.auto_restart = false;
        spec.tags = tags.iter().map(|s| s.to_string()).collect();
        for (k, v) in env_vars {
            spec.env.insert((*k).to_string(), (*v).to_string());
        }
        self.rpc(json!({ "type": "start", "spec": spec }))
    }

    pub fn app_state(&self, name: &str) -> Option<(String, Option<u32>)> {
        let status = self.rpc(json!({ "type": "status" }));
        status["apps"]
            .as_array()?
            .iter()
            .find(|x| x["spec"]["name"] == name)
            .map(|x| {
                (
                    x["state"]["status"].as_str().unwrap_or("").to_string(),
                    x["state"]["pid"].as_u64().map(|p| p as u32),
                )
            })
    }

    pub fn wait_running(&self, name: &str) -> u32 {
        let mut pid = 0;
        assert!(
            wait_for(20, || {
                pid = self.app_state(name).and_then(|(_, pid)| pid).unwrap_or(0);
                pid != 0
            }),
            "{name} did not come up"
        );
        pid
    }

    pub fn delete_all(&self) {
        let _ = self.rpc(json!({ "type": "delete", "selector": { "by": "all" } }));
    }

    pub fn adapter_pids(&self) -> Vec<i32> {
        let exe = self.home.join("adapters").join("installed").join(ADAPTER);
        adapter_pids_in(Path::new("/proc"), &exe).expect("scan /proc")
    }

    pub fn audit_lines(&self) -> Vec<Value> {
        let mut lines = Vec::new();
        let dir = self.home.join("audit");
        if let Ok(entries) = std::fs::read_dir(&dir) {
            let mut files: Vec<_> = entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| {
                    p.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.starts_with("audit.jsonl"))
                })
                .collect();
            files.sort();
            for f in files {
                let text = std::fs::read_to_string(f).unwrap_or_default();
                for line in text.lines() {
                    if let Ok(val) = serde_json::from_str::<Value>(line) {
                        lines.push(val);
                    }
                }
            }
        }
        lines
    }

    /// Spawn `oxidepm mcp` with piped stdin/stdout (non-TTY) and optional `OXIDEPM_ACTOR`.
    pub fn spawn_mcp(&self, actor: Option<&str>) -> McpSession {
        let mut cmd = self.cli_command(&["mcp"]);
        if let Some(a) = actor {
            cmd.env("OXIDEPM_ACTOR", a);
        }
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn oxidepm mcp");
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        McpSession {
            child,
            stdin: Some(stdin),
            stdout,
        }
    }
}

pub struct McpSession {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
}

impl McpSession {
    pub fn send_raw(&mut self, bytes: &[u8]) {
        let stdin = self.stdin.as_mut().expect("stdin still open");
        stdin.write_all(bytes).expect("write stdin");
        stdin.flush().expect("flush stdin");
    }

    pub fn send_json(&mut self, msg: &Value) {
        let mut line = serde_json::to_string(msg).unwrap();
        line.push('\n');
        self.send_raw(line.as_bytes());
    }

    pub fn read_json(&mut self) -> Value {
        let mut line = String::new();
        let n = self.stdout.read_line(&mut line).expect("read stdout line");
        assert!(n > 0, "unexpected EOF waiting for JSON-RPC response");
        serde_json::from_str(&line).unwrap_or_else(|e| {
            panic!("stdout line was not valid JSON-RPC ({e}): {line:?}");
        })
    }

    pub fn call_tool(&mut self, id: i64, name: &str, arguments: Value) -> (Value, bool) {
        self.send_json(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": { "name": name, "arguments": arguments }
        }));
        let resp = self.read_json();
        assert_eq!(resp["id"], id, "unexpected reply: {resp}");
        assert!(
            resp.get("result").is_some(),
            "expected tool result for {name}, got {resp}"
        );
        let is_error = resp["result"]["isError"].as_bool().unwrap_or(false);
        let text = resp["result"]["content"][0]["text"].as_str().unwrap();
        let parsed: Value = serde_json::from_str(text).expect("tool content is JSON");
        (parsed, is_error)
    }

    pub fn initialize(&mut self, version: &str) -> Value {
        self.send_json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "protocolVersion": version }
        }));
        let init = self.read_json();
        self.send_json(&json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        }));
        init
    }

    pub fn close_and_wait(mut self) -> (i32, String) {
        // Close stdin -> MCP server sees EOF and exits cleanly.
        drop(self.stdin.take());
        // Verify no stray trailing bytes on stdout after EOF.
        let mut extra = String::new();
        let n = self.stdout.read_line(&mut extra).unwrap_or(0);
        assert_eq!(n, 0, "unexpected trailing stdout after EOF: {extra:?}");
        let code = wait_child(&mut self.child, 20).expect("oxidepm mcp did not exit in time");
        let mut stderr = String::new();
        if let Some(mut s) = self.child.stderr.take() {
            let _ = std::io::Read::read_to_string(&mut s, &mut stderr);
        }
        (code, stderr)
    }
}

fn adapter_pids_in(procfs: &Path, exe: &Path) -> std::io::Result<Vec<i32>> {
    let entries = std::fs::read_dir(procfs)?;
    let mut pids = Vec::new();
    for entry in entries {
        let entry = entry?;
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<i32>().ok())
        else {
            continue;
        };
        match std::fs::read_link(entry.path().join("exe")) {
            Ok(target) if target.starts_with(exe) => pids.push(pid),
            Ok(_) => {}
            Err(error)
                if matches!(
                    error.kind(),
                    ErrorKind::NotFound | ErrorKind::PermissionDenied
                ) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(pids)
}

pub fn wait_child(child: &mut Child, secs: u64) -> Option<i32> {
    let deadline = Instant::now() + Duration::from_secs(secs);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status.code().or(Some(-1));
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        if self.daemon.is_some() {
            self.delete_all();
        }
        if let Some(mut child) = self.daemon.take() {
            let _ = nix::sys::signal::kill(
                nix::unistd::Pid::from_raw(child.id() as i32),
                nix::sys::signal::Signal::SIGTERM,
            );
            let deadline = Instant::now() + Duration::from_secs(15);
            while Instant::now() < deadline {
                if matches!(child.try_wait(), Ok(Some(_))) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}
