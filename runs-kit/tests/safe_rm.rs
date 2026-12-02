use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{symlink, MetadataExt};
use std::path::{Path, PathBuf};
use std::process::Command;

use oxidepm_adapter_runs_kit::safe_rm::{list_tree, remove_tree, RemoveReport};
use tempfile::tempdir;

#[test]
fn lists_and_removes_a_nested_tree_without_following_links() {
    let temp = tempdir().unwrap();
    let root = temp.path().join("tree");
    let outside = temp.path().join("outside");
    fs::create_dir_all(root.join("nested/empty")).unwrap();
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("keep"), "untouched").unwrap();
    fs::write(root.join("plain"), "abcd").unwrap();
    fs::write(root.join("nested/file"), "xy").unwrap();
    symlink(&outside, root.join("nested/link")).unwrap();
    assert_eq!(
        list_tree(&root).unwrap(),
        [
            (PathBuf::from("nested"), 0),
            (PathBuf::from("nested/empty"), 0),
            (PathBuf::from("nested/file"), 2),
            (PathBuf::from("nested/link"), 0),
            (PathBuf::from("plain"), 4),
        ]
    );
    assert_eq!(fs::read(root.join("nested/file")).unwrap(), b"xy");
    assert_eq!(
        remove_tree(&root, temp.path()).unwrap(),
        RemoveReport {
            files: 3,
            directories: 3,
            bytes: 6
        }
    );
    assert!(!root.exists());
    assert_eq!(fs::read(outside.join("keep")).unwrap(), b"untouched");
}

#[test]
fn refuses_symlink_roots_and_symlink_ancestors() {
    let temp = tempdir().unwrap();
    let base = temp.path().join("base");
    let outside = temp.path().join("outside");
    fs::create_dir(&base).unwrap();
    fs::create_dir_all(outside.join("nested")).unwrap();
    fs::write(outside.join("nested/keep"), "untouched").unwrap();
    let link = base.join("link");
    symlink(&outside, &link).unwrap();
    for root in [&link, &link.join("nested")] {
        assert!(remove_tree(root, &base).is_err());
        assert!(list_tree(root).is_err());
    }
    assert!(remove_tree(&link.join("nested"), &link).is_err());
    assert!(link.is_symlink());
    assert_eq!(fs::read(outside.join("nested/keep")).unwrap(), b"untouched");
}

#[test]
fn refuses_a_root_at_or_outside_the_boundary() {
    let temp = tempdir().unwrap();
    let base = temp.path().join("base");
    let sibling = temp.path().join("base-other");
    fs::create_dir(&base).unwrap();
    fs::create_dir(&sibling).unwrap();
    fs::write(base.join("keep"), "untouched").unwrap();
    fs::write(sibling.join("keep"), "untouched").unwrap();
    for root in [
        &base,
        &base.join("."),
        &sibling,
        &base.join("../base-other"),
    ] {
        assert!(remove_tree(root, &base).is_err());
    }
    assert!(remove_tree(&base.join("keep"), &base).is_err());
    assert_eq!(fs::read(base.join("keep")).unwrap(), b"untouched");
    assert_eq!(fs::read(sibling.join("keep")).unwrap(), b"untouched");
}

#[test]
fn refuses_to_cross_mounts() {
    const FIXTURE: &str = "OXIDEPM_RUNS_KIT_MOUNT_FIXTURE";
    if let Some(location) = std::env::var_os(FIXTURE) {
        assert_mount_boundaries(Path::new(&location));
        return;
    }

    let probe = Command::new("unshare").args(["-Ur", "-m", "true"]).output();
    match probe {
        Ok(output) if output.status.success() => {}
        Ok(output) => {
            eprintln!(
                "skipping mount fixture: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            eprintln!("skipping mount fixture: unshare is unavailable");
            return;
        }
        Err(error) => panic!("could not check mount namespace support: {error}"),
    }

    let temp = tempdir().unwrap();
    let output = Command::new("unshare")
        .args(["-Ur", "-m"])
        .arg(std::env::current_exe().unwrap())
        .args(["--exact", "refuses_to_cross_mounts", "--nocapture"])
        .env(FIXTURE, temp.path())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn assert_mount_boundaries(base: &Path) {
    use std::ffi::CString;

    let tree = base.join("tree");
    let mounted = tree.join("mounted");
    fs::create_dir_all(&mounted).unwrap();
    let target = CString::new(mounted.as_os_str().as_bytes()).unwrap();
    // SAFETY: The pointers are valid C strings. The test runs in a private mount namespace.
    let result = unsafe {
        libc::mount(
            c"none".as_ptr(),
            target.as_ptr(),
            c"tmpfs".as_ptr(),
            0,
            std::ptr::null(),
        )
    };
    assert_eq!(result, 0, "{}", io::Error::last_os_error());
    assert_ne!(
        fs::metadata(&mounted).unwrap().dev(),
        fs::metadata(&tree).unwrap().dev()
    );
    assert_mount_is_untouched(base, &tree, &mounted);
    // SAFETY: The pointer remains valid and names the private mount just created.
    assert_eq!(unsafe { libc::umount(target.as_ptr()) }, 0);

    let source = CString::new(base.join("source").as_os_str().as_bytes()).unwrap();
    fs::create_dir(base.join("source")).unwrap();
    // SAFETY: Both paths name directories created by this test in the private mount namespace.
    let result = unsafe {
        libc::mount(
            source.as_ptr(),
            target.as_ptr(),
            std::ptr::null(),
            libc::MS_BIND,
            std::ptr::null(),
        )
    };
    assert_eq!(result, 0, "{}", io::Error::last_os_error());
    assert_eq!(
        fs::metadata(&mounted).unwrap().dev(),
        fs::metadata(&tree).unwrap().dev()
    );
    assert_mount_is_untouched(base, &tree, &mounted);
    assert_eq!(fs::read(base.join("source/keep")).unwrap(), b"untouched");
}

fn assert_mount_is_untouched(base: &Path, tree: &Path, mounted: &Path) {
    fs::write(mounted.join("keep"), "untouched").unwrap();
    assert_eq!(
        list_tree(tree).unwrap_err().raw_os_error(),
        Some(libc::EXDEV)
    );
    assert_eq!(
        remove_tree(mounted, base).unwrap_err().raw_os_error(),
        Some(libc::EXDEV)
    );
    assert_eq!(
        remove_tree(tree, base).unwrap_err().raw_os_error(),
        Some(libc::EXDEV)
    );
    assert_eq!(fs::read(mounted.join("keep")).unwrap(), b"untouched");
}
