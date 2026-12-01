use oxidepm_adapter_guard::config::Config;

const UUID: &str = "00000000-0000-4000-8000-000000000001";
const CONFIG: &str = "[mounts]\nbuild = '/mnt/build'\n[space.build]\nmount = 'build'";

#[test]
fn names_missing_and_invalid_space_settings() {
    for (settings, expected) in [
        (CONFIG.to_owned(), "space.build.uuid is required"),
        (
            format!("{CONFIG}\nuuid = '../other'"),
            "space.build.uuid must be a filesystem UUID",
        ),
        (
            format!("{CONFIG}\nuuid = '{UUID}'\nmetadata_used_max_percent = 101"),
            "space.build.metadata_used_max_percent",
        ),
        (
            format!("[space.build]\nmount = 'unknown'\nuuid = '{UUID}'"),
            "space.build.mount needs a configured mount",
        ),
    ] {
        let error = Config::parse(&settings).unwrap_err().to_string();
        assert!(error.starts_with("E_GUARD_CONFIG_SPACE"), "{error}");
        assert!(error.contains(expected), "{error}");
    }
}

#[test]
fn no_code_in_the_crate_can_spawn_a_process() {
    use std::fs;
    use std::path::{Path, PathBuf};

    let mut directories = vec![PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src")];
    while let Some(directory) = directories.pop() {
        for entry in fs::read_dir(directory).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                directories.push(path);
            } else if path.extension() == Some(Path::new("rs").as_os_str()) {
                let text = fs::read_to_string(&path).unwrap();
                for forbidden in ["std::process", "tokio::process"] {
                    assert!(
                        !text.contains(forbidden),
                        "{forbidden} in {}",
                        path.display()
                    );
                }
                assert!(
                    !text
                        .split(|ch: char| !ch.is_alphanumeric() && ch != '_')
                        .any(|word| word == "Command"),
                    "Command in {}",
                    path.display()
                );
            }
        }
    }
}
