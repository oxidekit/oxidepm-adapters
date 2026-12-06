#![allow(dead_code)]

use std::fs::{self, File};
use std::io::Write;
use std::os::fd::FromRawFd;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use oxidepm_adapter_kit::state::StateDir;
use oxidepm_runtime_testkit::{core_bins, wait_for, Adapter, Env, Run};
use serde_json::{json, Value};

pub const NAME: &str = "secrets";

pub fn import(adapter: &Adapter) -> (Env, String) {
    let package = adapter.package();
    let env = Env::bare(&[]);
    let archive = env.dir.path().join("service.tar.gz");
    fs::write(&archive, package.archive).unwrap();
    let result = env.cli_raw(&[
        "adapter",
        "import",
        archive.to_str().unwrap(),
        "--sha256",
        &package.archive_sha,
    ]);
    assert_eq!(result.code, 0, "{}", result.all());
    (env, package.fingerprint)
}

pub fn info(env: &Env, name: &str) -> Value {
    let result = env.cli_raw(&["--json", "adapter", "info", name]);
    assert_eq!(result.code, 0, "{}", result.all());
    serde_json::from_str(&result.stdout).unwrap()
}

pub fn enable(env: &Env, name: &str, fingerprint: &str) -> Run {
    env.cli_raw(&["adapter", "enable", name, "--accept", fingerprint])
}

pub fn assert_confined(env: &Env, name: &str) {
    assert!(
        wait_for(10, || info(env, name)["state"] == "ready"),
        "{}",
        env.daemon_stderr()
    );
    let outcome = info(env, name);
    assert_eq!(outcome["enforced"]["allow_unenforced"], false);
    // Spawning is open to any program, so the self-test reports it as not enforced.
    for needed in ["fs_read", "fs_write"] {
        assert!(outcome["enforced"]["enforced"]
            .as_array()
            .unwrap()
            .contains(&json!(needed)));
    }
}

pub fn fixture_manifest(manifest: &str) -> Value {
    let mut manifest: Value = serde_json::from_str(manifest).unwrap();
    manifest["permissions"]["requires_enforcement"] = json!(["fs_read", "fs_write"]);
    manifest
}

/// The real adapter, enabled. `None` where the daemon refuses its network requirement
/// (Landlock without pathname socket rules), after checking that refusal.
pub fn service() -> Option<Env> {
    let adapter = Adapter::new(
        env!("CARGO_MANIFEST_DIR"),
        env!("CARGO_BIN_EXE_oxidepm-secrets"),
    );
    let (env, fingerprint) = import(&adapter);
    let enabled = enable(&env, NAME, &fingerprint);
    if !env.rpc(json!({"type": "daemon_status"}))["sandbox"]["landlock_unix_connect"]
        .as_bool()
        .unwrap()
    {
        assert_ne!(enabled.code, 0, "{}", enabled.all());
        assert!(
            enabled
                .all()
                .contains("requires the sandbox to enforce network"),
            "{}",
            enabled.all()
        );
        assert_eq!(info(&env, NAME)["enabled"], false);
        return None;
    }
    assert_eq!(enabled.code, 0, "{}", enabled.all());
    assert_confined(&env, NAME);
    Some(env)
}

/// A standard program by its resolved path, as a policy must name it.
pub fn program(name: &str) -> String {
    fs::canonicalize(PathBuf::from("/bin").join(name))
        .unwrap()
        .to_str()
        .unwrap()
        .into()
}

pub fn write_private(env: &Env, name: &str, bytes: &[u8]) {
    StateDir::open(env.adapter_state_dir(NAME))
        .unwrap()
        .write_private(name, bytes)
        .unwrap();
}

pub fn write_policy(env: &Env, policy: &str) {
    write_private(env, "policy.toml", policy.as_bytes());
}

pub fn invoke(env: &Env, args: &[&str]) -> Run {
    let mut command = vec!["--json", NAME];
    command.extend_from_slice(args);
    env.cli_raw(&command)
}

pub fn result(run: Run) -> Value {
    assert_eq!(run.code, 0, "{}", run.all());
    serde_json::from_str::<Value>(&run.stdout).unwrap()["result"].clone()
}

pub fn refused(run: Run, code: &str) {
    assert_ne!(run.code, 0, "{}", run.all());
    let value: Value = serde_json::from_str(&run.stdout).unwrap();
    assert_eq!(value["result"]["code"], code, "{}", run.all());
}

pub fn approval(env: &Env, id: &str) -> Value {
    env.rpc(json!({"type": "approval.show", "id": id}))["approval"].clone()
}

pub fn uses(env: &Env) -> Value {
    serde_json::from_slice(&fs::read(env.adapter_state_dir(NAME).join("uses.json")).unwrap())
        .unwrap()
}

pub fn approve(env: &Env, id: &str) {
    decide(env, id, "approve");
}

/// Approve or deny from a terminal, as the CLI requires.
pub fn decide(env: &Env, id: &str, word: &str) {
    let (mut master_fd, mut slave_fd) = (-1, -1);
    // SAFETY: both output pointers refer to initialized integers.
    assert_eq!(
        unsafe {
            libc::openpty(
                &mut master_fd,
                &mut slave_fd,
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null(),
            )
        },
        0
    );
    // SAFETY: openpty returned two owned descriptors.
    let (mut master, slave) =
        unsafe { (File::from_raw_fd(master_fd), File::from_raw_fd(slave_fd)) };
    let mut command = Command::new(&core_bins().cli);
    command
        .args(["approvals", word, id])
        .env("HOME", &env.home)
        .env("OXIDEPM_HOME", &env.home)
        .env_remove("OXIDEPM_ACTOR")
        .current_dir(env.project())
        .stdin(Stdio::from(slave.try_clone().unwrap()))
        .stdout(Stdio::from(slave))
        .stderr(Stdio::piped());
    // SAFETY: setsid and ioctl run in the child before exec on its configured stdin.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = command.spawn().unwrap();
    writeln!(master, "{word}").unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}
