use std::fs::{self, File};
use std::io::{self, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use oxidepm_core::fsutil::write_atomic;
use serde::{Deserialize, Serialize};

const STATE_FILE: &str = "state.json";
const SCHEMA_VERSION: u64 = 1;

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct State {
    schema_version: u64,
}

impl State {
    /// Read the committed state, creating an empty state on first startup.
    pub fn open(state_dir: &Path) -> io::Result<Self> {
        let path = state_dir.join(STATE_FILE);
        match fs::symlink_metadata(&path) {
            Ok(metadata) => {
                if !metadata.is_file() || metadata.permissions().mode() & 0o077 != 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "state must be a regular file with owner-only permissions",
                    ));
                }
                let state: Self = serde_json::from_reader(BufReader::new(File::open(&path)?))?;
                if state.schema_version != SCHEMA_VERSION {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!(
                            "unsupported state schema version {} (expected {SCHEMA_VERSION})",
                            state.schema_version
                        ),
                    ));
                }
                Ok(state)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let state = Self {
                    schema_version: SCHEMA_VERSION,
                };
                let mut bytes = serde_json::to_vec(&state)?;
                bytes.push(b'\n');
                write_atomic(&path, &bytes, true)?;
                Ok(state)
            }
            Err(error) => Err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_round_trips_with_private_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let state = State::open(dir.path()).unwrap();
        let path = dir.path().join(STATE_FILE);
        let mode = fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "{\"schema_version\":1}\n"
        );
        assert_eq!(State::open(dir.path()).unwrap(), state);
    }

    #[test]
    fn interrupted_write_keeps_the_committed_state() {
        let dir = tempfile::tempdir().unwrap();
        let state = State::open(dir.path()).unwrap();
        let committed = dir.path().join(STATE_FILE);
        let before = fs::read(&committed).unwrap();

        // Simulate a crash after a partial temporary write and before rename.
        let pending = dir.path().join(".state.json.1234.0.tmp");
        fs::write(&pending, b"{\"schema_version\":").unwrap();

        assert_eq!(State::open(dir.path()).unwrap(), state);
        assert_eq!(fs::read(committed).unwrap(), before);
    }

    #[test]
    fn refuses_a_newer_state_version_without_replacing_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(STATE_FILE);
        let newer = b"{\"schema_version\":2,\"next\":true}\n";
        write_atomic(&path, newer, true).unwrap();

        let error = State::open(dir.path()).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(error
            .to_string()
            .contains("unsupported state schema version 2"));
        assert_eq!(fs::read(path).unwrap(), newer);
    }

    #[test]
    fn malformed_state_is_preserved_and_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(STATE_FILE);
        let malformed = b"{}";
        write_atomic(&path, malformed, true).unwrap();

        let error = State::open(dir.path()).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(fs::read(path).unwrap(), malformed);
    }

    #[test]
    fn refuses_state_with_group_permissions() {
        let dir = tempfile::tempdir().unwrap();
        State::open(dir.path()).unwrap();
        let path = dir.path().join(STATE_FILE);
        fs::set_permissions(path, fs::Permissions::from_mode(0o640)).unwrap();

        let error = State::open(dir.path()).unwrap_err();
        assert!(error.to_string().contains("owner-only permissions"));
    }
}
