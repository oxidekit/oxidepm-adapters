//! Bundle files under `<state>/bundles/` with a checksum manifest.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::build::bundle_token;
use crate::fsutil::{read_capped, Lock};
use crate::model::{
    hex, invalid, is_bundle_id, is_sentinel_item_id, Bundle, Error, MAX_BUNDLE_BYTES, MAX_ITEMS,
};

const MANIFEST: &str = "manifest.json";
const LOCK: &str = "manifest.lock";
const MAX_KEPT: usize = 128;
const MAX_MANIFEST_BYTES: u64 = 64 * 1024;
const MAX_SENTINEL_ID_BYTES: u64 = MAX_ITEMS as u64 * 9 * 1024;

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
        Self::check_dir(&dir)?;
        Ok(Self { dir })
    }

    fn check_dir(dir: &Path) -> Result<(), Error> {
        let meta = fs::symlink_metadata(dir)?;
        if !meta.is_dir() || meta.permissions().mode() & 0o022 != 0 {
            return Err(invalid("bundle directory is not private"));
        }
        Ok(())
    }

    /// Read the retained snapshot newest first, without creating a directory or lock.
    pub fn recent_read_only(state: &Path) -> Result<Vec<Bundle>, Error> {
        let dir = state.join("bundles");
        match Self::check_dir(&dir) {
            Ok(()) => {}
            Err(Error::Io(err)) if err.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Vec::new())
            }
            Err(error) => return Err(error),
        }
        let store = Self { dir };
        let lock_path = store.dir.join(LOCK);
        let _lock = match Lock::shared_existing(&lock_path)? {
            Some(lock) => lock,
            None if fs::read_dir(&store.dir)?.next().is_none() => return Ok(Vec::new()),
            // A writer may have started since the first lookup.
            None => Lock::shared_existing(&lock_path)?
                .ok_or_else(|| invalid("bundle manifest lock is missing"))?,
        };
        let Some(manifest) = store.read_manifest()? else {
            for entry in fs::read_dir(&store.dir)? {
                if entry?.file_name() != LOCK {
                    return Err(invalid("bundle manifest is missing"));
                }
            }
            return Ok(Vec::new());
        };
        // Writers keep the manifest ordered by creation time and id.
        if !manifest
            .entries
            .windows(2)
            .all(|pair| (pair[0].created, &pair[0].id) < (pair[1].created, &pair[1].id))
        {
            return Err(invalid("bundle manifest entries are out of order"));
        }
        let mut ids = BTreeSet::new();
        if !manifest.entries.iter().all(|entry| ids.insert(&entry.id)) {
            return Err(invalid("bundle manifest contains duplicate ids"));
        }
        manifest
            .entries
            .iter()
            .rev()
            .take(MAX_KEPT)
            .map(|entry| {
                let bundle = store.read_entry(entry)?;
                if bundle.created != entry.created {
                    return Err(invalid("bundle creation time does not match the manifest"));
                }
                Ok(bundle)
            })
            .collect()
    }

    /// Validate and write a bundle, then record its checksum. Old bundles beyond the
    /// retention limit are removed.
    pub fn write(&self, bundle: &Bundle) -> Result<(), Error> {
        self.write_with_sentinel_ids(bundle, &[])
    }

    /// Keep original sentinel ids locally for bundles that hash those ids.
    pub fn write_with_sentinel_ids(&self, bundle: &Bundle, ids: &[String]) -> Result<(), Error> {
        self.write_inner(bundle, None, ids).map(|_| ())
    }

    /// Reuse a stored snapshot of the same evidence, even if the request time changed.
    pub fn write_for_explanation(&self, bundle: &Bundle, ids: &[String]) -> Result<String, Error> {
        let mut content = bundle.clone();
        content.created = 0;
        self.write_inner(bundle, Some(content.compute_id()), ids)
    }

    fn write_inner(
        &self,
        bundle: &Bundle,
        content_id: Option<String>,
        ids: &[String],
    ) -> Result<String, Error> {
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
                self.store_sentinel_ids(&entry.id, &stored, ids)?;
                return Ok(entry.id.clone());
            }
        }
        self.put(&format!("{}.json", bundle.bundle_id), &bytes)?;
        self.store_sentinel_ids(&bundle.bundle_id, bundle, ids)?;
        let content_id = content_id.or_else(|| {
            manifest
                .entries
                .iter()
                .find(|entry| entry.id == bundle.bundle_id)?
                .content_id
                .clone()
        });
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
            for name in [format!("{}.json", old.id), sentinel_id_file(&old.id)] {
                match fs::remove_file(self.dir.join(name)) {
                    Ok(()) => {}
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                    Err(err) => return Err(err.into()),
                }
            }
        }
        Ok(bundle.bundle_id.clone())
    }

    fn store_sentinel_ids(&self, id: &str, bundle: &Bundle, ids: &[String]) -> Result<(), Error> {
        let aliases: BTreeMap<_, _> = ids
            .iter()
            .filter(|original| is_sentinel_item_id(original))
            .filter_map(|original| {
                let token = bundle_token(original);
                (token != *original && bundle.items.iter().any(|item| item.id == token))
                    .then_some((token, original))
            })
            .collect();
        if !aliases.is_empty() {
            let bytes = serde_json::to_vec(&aliases).expect("sentinel ids serialize");
            self.put(&sentinel_id_file(id), &bytes)?;
        }
        Ok(())
    }

    /// Original sentinel ids for a retained bundle. Older bundles may only have hashed labels.
    pub fn sentinel_ids(&self, id: &str, limit: usize) -> Result<Vec<String>, Error> {
        if !is_bundle_id(id) {
            return Err(invalid("not a bundle id"));
        }
        let _lock = Lock::exclusive(&self.dir.join(LOCK))?;
        let manifest = self.manifest()?;
        let Some(entry) = manifest.entries.iter().find(|entry| entry.id == id) else {
            return Ok(Vec::new());
        };
        let bundle = self.read_entry(entry)?;
        let aliases: BTreeMap<String, String> =
            match read_capped(&self.dir.join(sentinel_id_file(id)), MAX_SENTINEL_ID_BYTES)? {
                Some(bytes) => serde_json::from_slice(&bytes)
                    .map_err(|_| invalid("sentinel item ids are not valid"))?,
                None => BTreeMap::new(),
            };
        let mut ids = Vec::new();
        for item in bundle.items {
            if ids.len() == limit {
                break;
            }
            if is_sentinel_item_id(&item.id) {
                ids.push(item.id);
            } else if let Some(original) = aliases.get(&item.id) {
                if !is_sentinel_item_id(original) || bundle_token(original) != item.id {
                    return Err(invalid("sentinel item id does not match its bundle label"));
                }
                ids.push(original.clone());
            }
        }
        Ok(ids)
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
        Ok(self.read_manifest()?.unwrap_or_default())
    }

    fn read_manifest(&self) -> Result<Option<Manifest>, Error> {
        let Some(bytes) = read_capped(&self.dir.join(MANIFEST), MAX_MANIFEST_BYTES)? else {
            return Ok(None);
        };
        let manifest: Manifest = serde_json::from_slice(&bytes)
            .map_err(|_| invalid("manifest is not valid JSON for the schema"))?;
        if manifest
            .entries
            .iter()
            .any(|entry| !is_bundle_id(&entry.id))
        {
            return Err(invalid("manifest contains an invalid bundle id"));
        }
        Ok(Some(manifest))
    }

    fn get(&self, name: &str, cap: u64) -> Result<Vec<u8>, Error> {
        read_capped(&self.dir.join(name), cap)?
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound).into())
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

fn sentinel_id_file(id: &str) -> String {
    format!("{id}.sentinel-ids.json")
}
