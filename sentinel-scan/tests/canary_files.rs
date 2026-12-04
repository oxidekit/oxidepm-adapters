mod support;

use std::fs::{self, File};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use oxidepm_adapter_sentinel::canary::Registry;
use oxidepm_adapter_sentinel::delta::Severity;
use oxidepm_adapter_sentinel_scan::confine::{Confined, Opener};
use oxidepm_adapter_sentinel_scan::repo::Scanner;
use rustix::fs::Timespec;
use rustix::fs::{utimensat, AtFlags, Timestamps, CWD};
use support::Fixture;

fn setup() -> (Fixture, String) {
    let fixture = Fixture::new();
    let mut registry = Registry::load(fixture.state.path()).unwrap();
    let token = registry
        .create(fixture.state.path(), "fixture".into(), 1_000)
        .unwrap();
    let path = fixture.root.path().join("decoy");
    fs::write(&path, token).unwrap();
    let settings = format!(
        "[[canary_files]]\npath = {:?}\ncanary = 'fixture'",
        path.to_str().unwrap()
    );
    (fixture, settings)
}

fn set_times(path: &Path, accessed: i64, modified: i64) {
    utimensat(
        CWD,
        path,
        &Timestamps {
            last_access: Timespec {
                tv_sec: accessed,
                tv_nsec: 0,
            },
            last_modification: Timespec {
                tv_sec: modified,
                tv_nsec: 0,
            },
        },
        AtFlags::SYMLINK_NOFOLLOW,
    )
    .unwrap();
}

fn has_item(scanner: &Scanner<Confined>, kind: &str) -> bool {
    scanner.store().engine().items().any(|(item, _)| {
        item.key.kind == kind
            && item.sample.severity == Severity::Critical
            && !item.sample.evidence_ids.is_empty()
    })
}

#[test]
fn stat_only_never_opens_the_file() {
    struct Recording {
        inner: Confined,
        reads: Arc<Mutex<Vec<PathBuf>>>,
    }

    impl Opener for Recording {
        fn root(&self) -> &Path {
            self.inner.root()
        }

        fn open_dir(&self, path: &Path) -> io::Result<File> {
            self.inner.open_dir(path)
        }

        fn open_file(&self, path: &Path) -> io::Result<File> {
            self.reads.lock().unwrap().push(self.root().join(path));
            self.inner.open_file(path)
        }
    }

    let (fixture, settings) = setup();
    let path = fixture.root.path().join("decoy");
    set_times(&path, 100, 200);
    let reads = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&reads);
    let mut scanner = Scanner::open_with(
        fixture.state.path(),
        &fixture.config(&settings),
        1_000,
        move |path| {
            Ok(Recording {
                inner: Confined::open(path)?,
                reads: Arc::clone(&recorded),
            })
        },
    )
    .unwrap();
    scanner.scan(1_000).unwrap();
    scanner.scan(2_000).unwrap();
    assert!(reads.lock().unwrap().iter().all(|read| read != &path));
    assert_eq!(fs::metadata(&path).unwrap().atime(), 100);
    assert!(scanner.store().engine().items().next().is_none());
}

#[test]
fn changed_missing_and_read_are_detected() {
    let (fixture, settings) = setup();
    let path = fixture.root.path().join("decoy");
    set_times(&path, 100, 200);
    let mut scanner = fixture.scanner(&settings);
    scanner.scan(1_000).unwrap();
    drop(scanner);

    set_times(&path, 300, 200);
    let mut scanner = fixture.scanner(&settings);
    scanner.scan(2_000).unwrap();
    assert!(has_item(&scanner, "canary_file_read"));

    fs::write(&path, "replacement content with a different size").unwrap();
    scanner.scan(3_000).unwrap();
    assert!(has_item(&scanner, "canary_file_changed"));

    fs::remove_file(&path).unwrap();
    scanner.scan(4_000).unwrap();
    assert!(has_item(&scanner, "canary_file_missing"));
}

#[test]
fn baseline_raises_nothing() {
    let (fixture, settings) = setup();
    set_times(&fixture.root.path().join("decoy"), 300, 200);
    let mut scanner = fixture.scanner(&settings);
    scanner.scan(1_000).unwrap();
    scanner.scan(2_000).unwrap();
    assert_eq!(scanner.store().engine().items().count(), 0);
}
