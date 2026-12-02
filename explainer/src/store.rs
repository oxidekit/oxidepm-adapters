//! Bundle files under `<state>/bundles/` with a checksum manifest.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use rustix::fs::OFlags;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::fsutil::Lock;
use crate::model::{hex, invalid, is_bundle_id, Bundle, Error, MAX_BUNDLE_BYTES};

const MANIFEST: &str = "manifest.json";
const LOCK: &str = "manifest.lock";
const MAX_KEPT: usize = 128;
const MAX_MANIFEST_BYTES: u64 = 64 * 1024;

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    entries: Vec<Entry>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    id: String,
    sha256: String,
    bytes: u64,
    created: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    content_id: Option<String>,
}

/// Writer and reader for the bundle directory. The directory is private to the owner.
pub struct BundleStore {
    dir: PathBuf,
}

impl BundleStore {
    /// Open `<state>/bundles`, creating it with owner-only access. A directory that other
    /// users can write to is refused.
    pub fn open(state: &Path) -> Result<Self, Error> {
        let dir = state.join("bundles");
        if !dir.exists() {
            fs::create_dir_all(&dir)?;
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
        }
        let meta = fs::symlink_metadata(&dir)?;
        if !meta.is_dir() || meta.permissions().mode() & 0o022 != 0 {
            return Err(invalid("bundle directory is not private"));
        }
        Ok(Self { dir })
    }

    /// Validate and write a bundle, then record its checksum. Old bundles beyond the
    /// retention limit are removed.
    pub fn write(&self, bundle: &Bundle) -> Result<(), Error> {
        self.write_inner(bundle, None).map(|_| ())
    }

    /// Reuse a stored snapshot of the same evidence, even if the request time changed.
    pub fn write_for_explanation(&self, bundle: &Bundle) -> Result<String, Error> {
        let mut content = bundle.clone();
        content.created = 0;
        self.write_inner(bundle, Some(content.compute_id()))
    }

    fn write_inner(&self, bundle: &Bundle, content_id: Option<String>) -> Result<String, Error> {
        bundle.validate()?;
        let _lock = Lock::exclusive(&self.dir.join(LOCK))?;
        let bytes = bundle.to_bytes();
        let mut manifest = self.manifest()?;
        if let Some(content_id) = &content_id {
            if let Some(entry) = manifest
                .entries
                .iter()
                .rev()
                .find(|entry| entry.content_id.as_ref() == Some(content_id))
            {
                let mut stored = self.read_entry(entry)?;
                stored.created = 0;
                if &stored.compute_id() != content_id {
                    return Err(invalid("bundle content does not match the manifest"));
                }
                return Ok(entry.id.clone());
            }
        }
        self.put(&format!("{}.json", bundle.bundle_id), &bytes)?;
        manifest
            .entries
            .retain(|entry| entry.id != bundle.bundle_id);
        manifest.entries.push(Entry {
            id: bundle.bundle_id.clone(),
            sha256: hex(&Sha256::digest(&bytes)),
            bytes: bytes.len() as u64,
            created: bundle.created,
            content_id,
        });
        manifest
            .entries
            .sort_by(|a, b| a.created.cmp(&b.created).then(a.id.cmp(&b.id)));
        let excess = manifest.entries.len().saturating_sub(MAX_KEPT);
        let expired: Vec<_> = manifest.entries.drain(..excess).collect();
        let text = serde_json::to_vec(&manifest).expect("manifest serializes");
        self.put(MANIFEST, &text)?;
        for old in expired {
            match fs::remove_file(self.dir.join(format!("{}.json", old.id))) {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Err(err.into()),
            }
        }
        Ok(bundle.bundle_id.clone())
    }

    /// Ids in the manifest, oldest first.
    pub fn list(&self) -> Result<Vec<String>, Error> {
        let _lock = Lock::exclusive(&self.dir.join(LOCK))?;
        Ok(self.manifest()?.entries.into_iter().map(|e| e.id).collect())
    }

    /// Read a bundle by id. The file must match the manifest checksum and pass validation.
    pub fn read(&self, id: &str) -> Result<Bundle, Error> {
        self.read_if_kept(id)?
            .ok_or_else(|| invalid("bundle is not in the manifest"))
    }

    /// Like read, but a bundle that is no longer retained is absent.
    pub fn read_if_kept(&self, id: &str) -> Result<Option<Bundle>, Error> {
        if !is_bundle_id(id) {
            return Err(invalid("not a bundle id"));
        }
        let _lock = Lock::exclusive(&self.dir.join(LOCK))?;
        let manifest = self.manifest()?;
        manifest
            .entries
            .iter()
            .find(|entry| entry.id == id)
            .map(|entry| self.read_entry(entry))
            .transpose()
    }

    /// Check every file listed in one manifest snapshot. Returns the number of bundles.
    pub fn verify(&self) -> Result<usize, Error> {
        let _lock = Lock::exclusive(&self.dir.join(LOCK))?;
        let manifest = self.manifest()?;
        for entry in &manifest.entries {
            self.read_entry(entry)?;
        }
        Ok(manifest.entries.len())
    }

    fn read_entry(&self, entry: &Entry) -> Result<Bundle, Error> {
        let id = &entry.id;
        let bytes = self.get(&format!("{id}.json"), MAX_BUNDLE_BYTES as u64)?;
        if hex(&Sha256::digest(&bytes)) != entry.sha256 || bytes.len() as u64 != entry.bytes {
            return Err(invalid("bundle does not match its checksum"));
        }
        let bundle: Bundle = serde_json::from_slice(&bytes)
            .map_err(|_| invalid("bundle is not valid JSON for the schema"))?;
        bundle.validate()?;
        if bundle.bundle_id != *id {
            return Err(invalid("bundle id does not match its file"));
        }
        Ok(bundle)
    }

    fn manifest(&self) -> Result<Manifest, Error> {
        match self.get(MANIFEST, MAX_MANIFEST_BYTES) {
            Ok(bytes) => {
                let manifest: Manifest = serde_json::from_slice(&bytes)
                    .map_err(|_| invalid("manifest is not valid JSON for the schema"))?;
                if manifest
                    .entries
                    .iter()
                    .any(|entry| !is_bundle_id(&entry.id))
                {
                    return Err(invalid("manifest contains an invalid bundle id"));
                }
                Ok(manifest)
            }
            Err(Error::Io(err)) if err.kind() == std::io::ErrorKind::NotFound => {
                Ok(Manifest::default())
            }
            Err(err) => Err(err),
        }
    }

    fn get(&self, name: &str, cap: u64) -> Result<Vec<u8>, Error> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(OFlags::NOFOLLOW.bits() as i32)
            .open(self.dir.join(name))?;
        let mut bytes = Vec::new();
        file.take(cap + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > cap {
            return Err(invalid("file is over its size cap"));
        }
        Ok(bytes)
    }

    fn put(&self, name: &str, bytes: &[u8]) -> Result<(), Error> {
        let staging = self.dir.join(format!("{name}.new"));
        let _ = fs::remove_file(&staging);
        let mut file: File = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&staging)?;
        file.write_all(bytes)?;
        file.sync_data()?;
        fs::rename(&staging, self.dir.join(name))?;
        File::open(&self.dir)?.sync_all()?;
        Ok(())
    }
}
