use std::fs::{self, FileType};
use std::io::{self, Read};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use serde::Serialize;
use sha2::{Digest, Sha256};

use super::spec::{local_path, open_regular, problem};

const MAX_FILES: usize = 20_000;
const MAX_BYTES: u64 = 1024 * 1024 * 1024;

#[derive(Serialize)]
pub(super) struct Site {
    pub path: PathBuf,
    pub digest: String,
    pub files: usize,
    pub bytes: u64,
}

impl Site {
    pub fn read(cwd: &Path, path: &str) -> io::Result<Self> {
        Self::scan(cwd, path).map_err(|error| problem("site_dir", error))
    }

    fn scan(cwd: &Path, path: &str) -> io::Result<Self> {
        let path = local_path(cwd, path)?;
        let mut entries = SiteEntries {
            root: &path,
            hash: Sha256::new(),
            files: 0,
            bytes: 0,
        };
        entries.walk(&path)?;
        let SiteEntries {
            hash, files, bytes, ..
        } = entries;
        Ok(Self {
            path,
            digest: format!("{:x}", hash.finalize()),
            files,
            bytes,
        })
    }
}

struct SiteEntries<'a> {
    root: &'a Path,
    hash: Sha256,
    files: usize,
    bytes: u64,
}

impl SiteEntries<'_> {
    fn walk(&mut self, dir: &Path) -> io::Result<()> {
        let metadata = fs::symlink_metadata(dir)?;
        if !metadata.is_dir() {
            return Err(io::Error::other(
                "expected a directory without symbolic links",
            ));
        }
        self.hash_path(b'd', dir, metadata.permissions().mode());
        let mut entries = fs::read_dir(dir)?
            .map(|entry| {
                let entry = entry?;
                let kind = entry.file_type()?;
                if kind.is_file() {
                    self.files += 1;
                    if self.files > MAX_FILES {
                        return Err(io::Error::other("site exceeds 20,000 files"));
                    }
                }
                let mut order = entry.file_name().into_encoded_bytes();
                if kind.is_dir() {
                    order.push(b'/');
                }
                Ok((order, entry, kind))
            })
            .collect::<io::Result<Vec<_>>>()?;
        entries.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        for (_, entry, kind) in entries {
            self.visit(&entry.path(), kind)?;
        }
        Ok(())
    }

    fn visit(&mut self, path: &Path, kind: FileType) -> io::Result<()> {
        if kind.is_dir() {
            return self.walk(path);
        }
        if !kind.is_file() {
            return Err(io::Error::other(
                "site may contain only directories and regular files, without symbolic links",
            ));
        }
        let file = open_regular(path)?;
        let metadata = file.metadata()?;
        let remaining = MAX_BYTES - self.bytes;
        if metadata.len() > remaining {
            return Err(io::Error::other("site exceeds 1 GiB"));
        }
        let mut hash = Sha256::new();
        let size = io::copy(&mut file.take(remaining + 1), &mut hash)?;
        if size != metadata.len() || size > remaining {
            return Err(io::Error::other("file size changed while reading the site"));
        }
        self.bytes += size;
        self.hash_path(b'f', path, metadata.permissions().mode());
        self.hash.update(size.to_be_bytes());
        self.hash.update(hash.finalize());
        Ok(())
    }

    fn hash_path(&mut self, kind: u8, path: &Path, mode: u32) {
        let relative = path
            .strip_prefix(self.root)
            .expect("path beneath site root");
        let bytes = relative.as_os_str().as_encoded_bytes();
        self.hash.update([kind]);
        self.hash.update((bytes.len() as u64).to_be_bytes());
        self.hash.update(bytes);
        self.hash.update(mode.to_be_bytes());
    }
}
