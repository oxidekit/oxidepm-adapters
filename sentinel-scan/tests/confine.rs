use std::fs::{self, File};
use std::io;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use oxidepm_adapter_sentinel_scan::config::Config;
use oxidepm_adapter_sentinel_scan::confine::{Confined, Opener};
use oxidepm_adapter_sentinel_scan::repo::Scanner;

struct Recording {
    inner: Confined,
    accesses: Arc<Mutex<Vec<PathBuf>>>,
}

impl Opener for Recording {
    fn root(&self) -> &Path {
        self.inner.root()
    }

    fn open_file(&self, relative: &Path) -> io::Result<File> {
        self.accesses
            .lock()
            .unwrap()
            .push(self.root().join(relative));
        self.inner.open_file(relative)
    }

    fn open_dir(&self, relative: &Path) -> io::Result<File> {
        self.accesses
            .lock()
            .unwrap()
            .push(self.root().join(relative));
        self.inner.open_dir(relative)
    }
}

fn settings(roots: &[&Path]) -> Config {
    let text = roots
        .iter()
        .enumerate()
        .map(|(i, root)| {
            format!(
                "[[repos]]\npath = {:?}\nlabel = 'repo-{i}'\n",
                root.to_str().unwrap()
            )
        })
        .collect::<String>();
    Config::parse(&text).unwrap()
}

fn init(root: &Path) {
    fs::create_dir_all(root.join(".git")).unwrap();
    fs::write(
        root.join(".git/config"),
        b"[core]\n  repositoryformatversion = 0\n",
    )
    .unwrap();
}

#[test]
fn only_listed_files_are_opened() {
    let dir = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    init(dir.path());
    fs::write(dir.path().join(".git/private"), b"private").unwrap();
    fs::write(dir.path().join("private"), b"private").unwrap();
    let accesses = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&accesses);
    let mut scanner =
        Scanner::open_with(state.path(), &settings(&[dir.path()]), 1000, move |path| {
            Ok(Recording {
                inner: Confined::open(path)?,
                accesses: Arc::clone(&recorded),
            })
        })
        .unwrap();
    assert_eq!(scanner.scan(1000).unwrap().scanned, 1);
    let accesses = accesses.lock().unwrap();
    assert!(accesses.contains(&dir.path().join(".git/config")));
    for path in accesses.iter() {
        let relative = path.strip_prefix(dir.path()).unwrap().to_str().unwrap();
        assert!(
            [
                ".git",
                ".git/config",
                ".git/HEAD",
                ".git/packed-refs",
                ".git/refs/remotes",
                ".git/logs/refs/remotes",
                ".git/logs/HEAD",
            ]
            .contains(&relative),
            "{relative}"
        );
    }
}

#[test]
fn a_symlink_inside_the_repo_is_never_followed() {
    let dir = tempfile::tempdir().unwrap();
    let external = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    init(dir.path());
    fs::remove_file(dir.path().join(".git/config")).unwrap();
    fs::write(
        external.path().join("config"),
        b"[remote \"external\"]\nurl = https://example.invalid/",
    )
    .unwrap();
    symlink(
        external.path().join("config"),
        dir.path().join(".git/config"),
    )
    .unwrap();
    let mut scanner = Scanner::open(state.path(), &settings(&[dir.path()]), 1000).unwrap();
    assert_eq!(scanner.scan(1000).unwrap().refused, ["repo-0"]);
    assert!(scanner.store().engine().items().next().is_none());
}

#[test]
fn a_git_file_pointing_outside_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let external = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    init(external.path());
    fs::write(
        dir.path().join(".git"),
        format!("gitdir: {}\n", external.path().join(".git").display()),
    )
    .unwrap();
    let mut scanner = Scanner::open(state.path(), &settings(&[dir.path()]), 1000).unwrap();
    assert_eq!(scanner.scan(1000).unwrap().refused, ["repo-0"]);
}

#[test]
fn a_git_file_pointing_at_another_configured_root_is_followed() {
    let dir = tempfile::tempdir().unwrap();
    let external = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    init(external.path());
    fs::write(
        dir.path().join(".git"),
        format!("gitdir: {}\n", external.path().join(".git").display()),
    )
    .unwrap();
    let mut scanner = Scanner::open(
        state.path(),
        &settings(&[dir.path(), external.path()]),
        1000,
    )
    .unwrap();
    assert_eq!(scanner.scan(1000).unwrap().scanned, 2);
}

#[test]
fn oversize_files_are_truncated_or_skipped() {
    let dir = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    init(dir.path());
    fs::write(dir.path().join(".git/config"), vec![b'x'; 1024 * 1024 + 1]).unwrap();
    let mut scanner = Scanner::open(state.path(), &settings(&[dir.path()]), 1000).unwrap();
    assert_eq!(scanner.scan(1000).unwrap().refused, ["repo-0"]);
}

#[test]
fn a_repo_outside_the_configured_roots_is_never_opened() {
    let dir = tempfile::tempdir().unwrap();
    let external = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    init(external.path());
    fs::write(
        dir.path().join(".git"),
        format!("gitdir: {}\n", external.path().join(".git").display()),
    )
    .unwrap();
    let accesses = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&accesses);
    let mut scanner =
        Scanner::open_with(state.path(), &settings(&[dir.path()]), 1000, move |path| {
            recorded.lock().unwrap().push(path.to_owned());
            Ok(Recording {
                inner: Confined::open(path)?,
                accesses: Arc::clone(&recorded),
            })
        })
        .unwrap();
    assert_eq!(scanner.scan(1000).unwrap().refused, ["repo-0"]);
    let accesses = accesses.lock().unwrap();
    assert!(accesses.contains(&dir.path().join(".git")));
    assert!(accesses.iter().all(|p| p.starts_with(dir.path())));
}
