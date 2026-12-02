use std::fs;
use std::os::unix::fs::symlink;

use oxidepm_adapter_runs_kit::confine::{confine, confine_remote, valid_branch, valid_host};
use tempfile::tempdir;

#[test]
fn confines_normal_nested_paths() {
    let base = tempdir().unwrap();
    fs::create_dir(base.path().join("nested")).unwrap();
    let expected = base.path().join("nested/output/file");
    assert_eq!(
        confine(base.path(), "nested/./output/file").unwrap(),
        expected
    );
    assert_eq!(
        confine(base.path(), expected.to_str().unwrap()).unwrap(),
        expected
    );
}

#[test]
fn refuses_invalid_and_outside_local_paths() {
    let temp = tempdir().unwrap();
    let base = temp.path().join("base");
    fs::create_dir(&base).unwrap();
    for path in [
        "",
        "name\0suffix",
        "../file",
        "dir/../file",
        "/outside/file",
    ] {
        assert!(confine(&base, path).is_err(), "{path:?}");
    }
    let sibling = temp.path().join("base-other/file");
    assert!(confine(&base, sibling.to_str().unwrap()).is_err());
}

#[test]
fn refuses_links_that_escape_or_cannot_be_resolved() {
    let temp = tempdir().unwrap();
    let base = temp.path().join("base");
    let outside = temp.path().join("outside");
    fs::create_dir_all(base.join("inside")).unwrap();
    fs::create_dir(&outside).unwrap();
    symlink(&outside, base.join("escape")).unwrap();
    symlink(outside.join("missing"), base.join("dangling")).unwrap();
    symlink("inside", base.join("alias")).unwrap();
    for path in ["escape", "escape/new/file", "dangling/new/file"] {
        assert!(confine(&base, path).is_err(), "{path}");
    }
    assert_eq!(
        confine(&base, "alias/new/file").unwrap(),
        base.join("alias/new/file")
    );
}

#[test]
fn confines_normalised_absolute_remote_paths() {
    assert_eq!(
        confine_remote("/srv/test", "/srv/test/releases/one").unwrap(),
        "/srv/test/releases/one"
    );
    assert_eq!(confine_remote("/", "/srv/test").unwrap(), "/srv/test");
    for path in [
        "releases/one",
        "/srv/test/../outside",
        "/srv/test//one",
        "/srv/test/./one",
        "/srv/test/one/",
        "/srv/test/new\nline",
        "/srv/test/null\0byte",
        "/srv/testing/one",
        "/outside",
    ] {
        assert!(confine_remote("/srv/test", path).is_err(), "{path:?}");
    }
    assert!(confine_remote("srv/test", "/srv/test/one").is_err());
    let exact = format!("/{}", "é".repeat(511)) + "x";
    assert_eq!(exact.len(), 1024);
    assert!(confine_remote("/", &exact).is_ok());
    assert!(confine_remote("/", &(exact + "x")).is_err());
}

#[test]
fn checks_host_and_branch_arguments() {
    assert!(valid_host("user@host.example.org"));
    assert!(valid_host("::1"));
    assert!(!valid_host("-option"));
    assert!(!valid_host("host/name"));
    assert!(!valid_host(&"a".repeat(254)));
    assert!(valid_branch("release/1.0"));
    assert!(!valid_branch("-option"));
    assert!(!valid_branch("branch..name"));
    assert!(!valid_branch("branch\nname"));
}
