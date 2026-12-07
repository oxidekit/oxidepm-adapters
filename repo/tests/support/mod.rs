#![allow(dead_code)]

use std::ffi::OsStr;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::Mutex;

use oxidepm_runtime_testkit::{core_bins, wait_for, Adapter, Env, Run};
use serde_json::{json, Value};
use tempfile::TempDir;

pub struct Fixture {
    pub root: TempDir,
    pub repo: PathBuf,
    pub state: PathBuf,
}

impl Fixture {
    pub fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let repo = root.path().join("repository");
        let state = root.path().join("state");
        fs::create_dir(&repo).unwrap();
        fs::create_dir(&state).unwrap();
        fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
        git(&repo, ["init", "-b", "main"]);
        fs::write(repo.join("README"), "original\n").unwrap();
        git(&repo, ["add", "."]);
        git(&repo, ["commit", "-m", "initial"]);
        git(&repo, ["update-ref", "refs/remotes/origin/main", "HEAD"]);
        Self { root, repo, state }
    }

    pub fn commit_file(&self, path: &str, data: impl AsRef<[u8]>) {
        let path = self.repo.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, data).unwrap();
        git(&self.repo, ["add", "."]);
        git(&self.repo, ["commit", "-m", "update"]);
    }

    pub fn configure(&self, options: &str) {
        configure(&self.state, &self.repo, options);
    }
}

pub fn configure(state: &Path, repo: &Path, options: &str) {
    let path = toml::Value::String(repo.to_str().unwrap().into());
    fs::write(
        state.join("repo.toml"),
        format!("[[repo]]\nname = \"example\"\npath = {path}\n{options}\n"),
    )
    .unwrap();
}

pub fn git<I, S>(dir: &Path, args: I) -> String
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    git_text(git_command(dir).args(args).output().unwrap())
}

pub fn git_command(dir: &Path) -> Command {
    let mut command = Command::new("/usr/bin/git");
    command
        .env_clear()
        .env("LANG", "C")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Fixture")
        .env("GIT_AUTHOR_EMAIL", "fixture@example.test")
        .env("GIT_COMMITTER_NAME", "Fixture")
        .env("GIT_COMMITTER_EMAIL", "fixture@example.test")
        .env("GIT_AUTHOR_DATE", "2026-01-02T01:02:03Z")
        .env("GIT_COMMITTER_DATE", "2026-01-02T01:02:03Z")
        .current_dir(dir);
    command
}

pub fn git_text(output: Output) -> String {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

pub struct Service {
    pub env: Env,
}

impl Service {
    pub fn start(repo: &Path, extra_write: Option<&Path>) -> Option<Self> {
        Some(Self::start_with_hosts(repo, extra_write, &[]))
    }

    pub fn start_with_hosts(repo: &Path, extra_write: Option<&Path>, extra_hosts: &[&str]) -> Self {
        static BUILD: Mutex<()> = Mutex::new(());
        let env = {
            let _building = BUILD.lock().unwrap_or_else(|error| error.into_inner());
            Env::bare(&[])
        };
        let mut adapter = Adapter::new(
            env!("CARGO_MANIFEST_DIR"),
            env!("CARGO_BIN_EXE_oxidepm-repo"),
        );
        let mut manifest: Value = serde_json::from_str(&adapter.manifest).unwrap();
        let read = manifest["permissions"]["fs"]["read"]
            .as_array_mut()
            .expect("fs.read array");
        read.push(json!(repo));
        if let Some(path) = extra_write {
            manifest["permissions"]["fs"]["write"] = json!(["$STATE", path]);
        }
        if !extra_hosts.is_empty() {
            let hosts = manifest["permissions"]["network"]["hosts"]
                .as_array_mut()
                .expect("network.hosts array");
            for host in extra_hosts {
                if !hosts
                    .iter()
                    .any(|existing| existing.as_str() == Some(*host))
                {
                    hosts.push(json!(host));
                }
            }
        }
        adapter.manifest = manifest.to_string();
        let package = adapter.package();
        let archive = env.dir.path().join("repo.tar.gz");
        fs::write(&archive, &package.archive).unwrap();
        let run = env.cli_raw(&[
            "adapter",
            "import",
            archive.to_str().unwrap(),
            "--sha256",
            &package.archive_sha,
        ]);
        assert_eq!(run.code, 0, "{}", run.all());
        let run = env.cli_raw(&[
            "adapter",
            "enable",
            "repo",
            "--accept",
            &package.fingerprint,
        ]);
        assert_eq!(run.code, 0, "{}\n{}", run.all(), env.daemon_stderr());
        assert!(
            wait_for(10, || {
                let run = env.cli_raw(&["--json", "adapter", "info", "repo"]);
                serde_json::from_str::<Value>(&run.stdout)
                    .is_ok_and(|info| info["state"] == "ready")
            }),
            "{}",
            env.daemon_stderr()
        );
        Self { env }
    }

    pub fn state(&self) -> PathBuf {
        self.env.adapter_state_dir("repo")
    }

    pub fn run(&self, args: &[&str]) -> (Run, Value) {
        let mut command = vec!["--json", "repo"];
        command.extend(args);
        let run = self.env.cli_raw(&command);
        let result =
            serde_json::from_str::<Value>(&run.stdout).unwrap_or_else(|_| panic!("{}", run.all()));
        (run, result["result"].clone())
    }

    pub fn run_with_env(&self, args: &[&str], extra_env: &[(&str, &str)]) -> Run {
        let mut command = Command::new(&core_bins().cli);
        command
            .env_clear()
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .env("HOME", &self.env.home)
            .env("OXIDEPM_HOME", &self.env.home)
            .envs(extra_env.iter().copied())
            .arg("--json")
            .arg("repo")
            .args(args)
            .current_dir(self.env.project())
            .stdin(Stdio::null());
        if let Some(abi) = std::env::var_os("OXIDEPM_TEST_LANDLOCK_ABI") {
            command.env("OXIDEPM_TEST_LANDLOCK_ABI", abi);
        }
        let out = command.output().expect("run oxidepm CLI");
        Run {
            code: out.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&out.stdout).to_string(),
            stderr: String::from_utf8_lossy(&out.stderr).to_string(),
        }
    }
}
