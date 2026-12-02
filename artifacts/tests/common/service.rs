use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::time::Duration;

use oxidepm_runtime_testkit::{Adapter, Env, Run};
use serde_json::{json, Value};

pub fn setup() -> Option<Env> {
    let env = Env::bare(&[]);
    let adapter = Adapter::new(
        env!("CARGO_MANIFEST_DIR"),
        env!("CARGO_BIN_EXE_oxidepm-artifacts"),
    );
    let package = adapter.package();
    let archive = env.dir.path().join("artifacts.tar.gz");
    fs::write(&archive, package.archive).unwrap();
    let imported = env.cli_raw(&[
        "adapter",
        "import",
        archive.to_str().unwrap(),
        "--sha256",
        &package.archive_sha,
    ]);
    assert_eq!(imported.code, 0, "{}", imported.all());

    let status = env.rpc(json!({"type": "daemon_status"}));
    let enforced = status["sandbox"]["landlock_unix_connect"]
        .as_bool()
        .unwrap();
    if std::env::var("OXIDEPM_TEST_LANDLOCK_ABI").as_deref() == Ok("8") {
        assert!(!enforced, "{status}");
    }
    let enable = env.cli_raw(&[
        "adapter",
        "enable",
        "artifacts",
        "--accept",
        &package.fingerprint,
    ]);
    if !enforced {
        assert_ne!(enable.code, 0, "{}", enable.all());
        assert!(
            enable
                .all()
                .contains("requires the sandbox to enforce network"),
            "{}",
            enable.all()
        );
        return None;
    }
    assert_eq!(enable.code, 0, "{}\n{}", enable.all(), env.daemon_stderr());
    Some(env)
}

pub fn invoke(env: &Env, options: &[&str], argv: &[&str]) -> Run {
    let mut args = vec!["--json"];
    args.extend_from_slice(options);
    args.push("artifacts");
    args.extend_from_slice(argv);
    env.cli_raw(&args)
}

pub fn result(run: Run) -> Value {
    assert_eq!(run.code, 0, "{}", run.all());
    serde_json::from_str::<Value>(&run.stdout).unwrap()["result"].clone()
}

#[allow(dead_code)]
pub fn agent_rpc(env: &Env, request: Value) -> Value {
    let mut socket = UnixStream::connect(env.home.join("agent.sock")).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let envelope = json!({
        "protocol": 2,
        "request_id": "artifacts",
        "actor": "ai:builder",
        "request": request,
    });
    writeln!(socket, "{envelope}").unwrap();
    let mut line = String::new();
    BufReader::new(socket).read_line(&mut line).unwrap();
    serde_json::from_str::<Value>(&line).unwrap()["response"].clone()
}

#[allow(dead_code)]
pub fn approve(env: &Env, id: &str) {
    use std::fs::File;
    use std::os::fd::FromRawFd;
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};

    let (mut master, mut slave) = (-1, -1);
    // SAFETY: the two output pointers refer to initialized integers. The optional
    // name, settings, and window size pointers are null.
    assert_eq!(
        unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null(),
            )
        },
        0
    );
    // SAFETY: openpty returned two new owned descriptors.
    let (mut master, slave) = unsafe { (File::from_raw_fd(master), File::from_raw_fd(slave)) };
    let mut command = Command::new(&oxidepm_runtime_testkit::core_bins().cli);
    command
        .args(["approvals", "approve", id])
        .env("HOME", &env.home)
        .env("OXIDEPM_HOME", &env.home)
        .env_remove("OXIDEPM_ACTOR")
        .current_dir(env.project())
        .stdin(Stdio::from(slave.try_clone().unwrap()))
        .stdout(Stdio::from(slave))
        .stderr(Stdio::piped());
    // SAFETY: setsid and ioctl run in the child before exec, on its configured stdin.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = command.spawn().unwrap();
    master.write_all(b"approve\n").unwrap();
    let exit = child.wait_with_output().unwrap();
    assert!(
        exit.status.success(),
        "{}",
        String::from_utf8_lossy(&exit.stderr)
    );
}
