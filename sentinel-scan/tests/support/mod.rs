use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use oxidepm_adapter_sentinel_scan::config::Config;
use oxidepm_adapter_sentinel_scan::confine::Confined;
use oxidepm_adapter_sentinel_scan::repo::Scanner;

pub struct Fixture {
    pub root: tempfile::TempDir,
    pub state: tempfile::TempDir,
}

impl Fixture {
    pub fn new() -> Self {
        let fixture = Self {
            root: tempfile::tempdir().unwrap(),
            state: tempfile::tempdir().unwrap(),
        };
        git(fixture.root.path(), &["init", "-q", "-b", "main"]);
        fixture
    }

    pub fn git(&self, args: &[&str]) -> Output {
        git(self.root.path(), args)
    }

    pub fn scanner(&self, settings: &str) -> Scanner<Confined> {
        let config = self.config(settings);
        Scanner::open(self.state.path(), &config, 1_000).unwrap()
    }

    pub fn config(&self, settings: &str) -> Config {
        let path = self.root.path().to_str().unwrap();
        Config::parse(&format!(
            "{settings}\n[[repos]]\nlabel = 'project'\npath = {path:?}\n"
        ))
        .unwrap()
    }
}

pub fn git_command(path: &Path) -> Command {
    let mut command = Command::new("git");
    command
        .current_dir(path)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", path)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Fixture")
        .env("GIT_AUTHOR_EMAIL", "fixture@example.invalid")
        .env("GIT_COMMITTER_NAME", "Fixture")
        .env("GIT_COMMITTER_EMAIL", "fixture@example.invalid");
    command
}

fn git(path: &Path, args: &[&str]) -> Output {
    let output = git_command(path).args(args).output().unwrap();
    assert!(
        output.status.success(),
        "Git fixture setup failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

#[allow(dead_code)]
pub fn commit(fixture: &Fixture, path: &str, body: impl AsRef<[u8]>) {
    fs::write(fixture.root.path().join(path), body).unwrap();
    fixture.git(&["add", "--", path]);
    fixture.git(&["commit", "-qm", "Fixture"]);
}
