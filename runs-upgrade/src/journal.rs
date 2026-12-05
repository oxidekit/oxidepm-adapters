//! Durable per-upgrade events, in instance order.

use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use oxidepm_adapter_runs::record::now_ms;
use rustix::fs::OFlags;
use serde_json::{json, Value};

use crate::spec::invalid;

pub(crate) struct Journal {
    file: File,
}

impl Journal {
    pub fn open(state: &Path, name: &str) -> io::Result<Self> {
        let dir = state.join("runs-upgrade");
        ensure_private_dir(&dir)?;
        let dir = dir.join(name);
        ensure_private_dir(&dir)?;
        let mut file = open_file(&dir.join("journal.jsonl"), true)?;
        if file.metadata()?.len() > 0 {
            let mut last = [0u8; 1];
            file.seek(SeekFrom::End(-1))?;
            file.read_exact(&mut last)?;
            if last[0] != b'\n' {
                return Err(invalid(
                    "journal has an incomplete entry; inspect it with status",
                ));
            }
        }
        File::open(dir)?.sync_all()?;
        Ok(Self { file })
    }

    pub fn append(&mut self, mut event: Value) -> io::Result<()> {
        event["at_ms"] = json!(now_ms());
        let mut line = serde_json::to_vec(&event).map_err(io::Error::other)?;
        line.push(b'\n');
        self.file.write_all(&line)?;
        self.file.sync_all()
    }

    pub fn latest(state: &Path, name: &str) -> io::Result<Option<Value>> {
        let path = Self::path(state, name);
        let mut file = match open_file(&path, false) {
            Ok(file) => BufReader::new(file),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let mut line = Vec::new();
        let mut last = None;
        while file.read_until(b'\n', &mut line)? > 0 {
            if !line.ends_with(b"\n") {
                break;
            }
            last = Some(serde_json::from_slice(&line).map_err(io::Error::other)?);
            line.clear();
        }
        Ok(last)
    }

    pub fn path(state: &Path, name: &str) -> PathBuf {
        state.join("runs-upgrade").join(name).join("journal.jsonl")
    }
}

fn ensure_private_dir(path: &Path) -> io::Result<()> {
    match DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => File::open(path.parent().expect("journal directory has a parent"))?.sync_all()?,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_dir() || meta.permissions().mode() & 0o077 != 0 {
        return Err(invalid("journal directory must be private"));
    }
    Ok(())
}

fn open_file(path: &Path, append: bool) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .append(append)
        .create(append)
        .mode(0o600)
        .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.permissions().mode() & 0o077 != 0 {
        return Err(invalid("journal must be a private regular file"));
    }
    Ok(file)
}
