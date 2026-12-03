//! Inspect archive metadata and local retention protections without following links.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use oxidepm_adapter_runs_kit::safe_rm::list_tree;
use rustix::fs::{
    self as at, AtFlags, Dir, FileType, FlockOperation, Mode, OFlags, ResolveFlags, Stat,
};
use rustix::io::Errno;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::package::record;
use crate::run;
use crate::validate::Limit;

const KEEP: &str = "KEEP";
pub const NEEDED: &str = "NEEDED";

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Identity {
    device: u64,
    inode: u64,
}

impl Identity {
    pub fn of(dir: &File) -> io::Result<Self> {
        let meta = dir.metadata()?;
        Ok(Self {
            device: meta.dev(),
            inode: meta.ino(),
        })
    }

    fn from_stat(stat: &Stat) -> Self {
        Self {
            device: stat.st_dev,
            inode: stat.st_ino,
        }
    }
}

pub struct Root {
    pub path: PathBuf,
    pub dir: File,
}

impl Root {
    pub fn open(cwd: &Path, path: &Path) -> io::Result<Self> {
        let path = run::inside(cwd, path, "archive root")
            .map_err(|run::Refused(error)| io::Error::new(io::ErrorKind::InvalidInput, error))?;
        let path: PathBuf = path.components().collect();
        if path == Path::new("/") {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "archive root cannot be /",
            ));
        }
        let dir = at::openat2(
            at::CWD,
            &path,
            record::DIR_FLAGS,
            Mode::empty(),
            ResolveFlags::NO_SYMLINKS,
        )?
        .into();
        Ok(Self { path, dir })
    }

    pub fn lock(&self, writing: bool) -> io::Result<()> {
        let operation = if writing {
            FlockOperation::NonBlockingLockExclusive
        } else {
            FlockOperation::NonBlockingLockShared
        };
        at::flock(&self.dir, operation).map_err(|error| match error {
            Errno::AGAIN => {
                io::Error::other("another retention command is using this archive root")
            }
            _ => error.into(),
        })
    }

    pub fn check_identity(&self, cwd: &Path) -> io::Result<()> {
        let current = Self::open(cwd, &self.path)?;
        if Identity::of(&current.dir)? != Identity::of(&self.dir)? {
            return Err(io::Error::other("archive root changed"));
        }
        Ok(())
    }

    pub fn keep_names(&self) -> io::Result<BTreeSet<String>> {
        let bytes = match record::read(&self.dir, KEEP, false) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(BTreeSet::new()),
            Err(error) => return Err(error),
        };
        let text =
            std::str::from_utf8(&bytes).map_err(|_| io::Error::other("KEEP must be UTF-8 text"))?;
        let mut names = BTreeSet::new();
        for (index, line) in text.lines().enumerate() {
            let name = line.split('#').next().unwrap_or_default().trim();
            if name.is_empty() {
                continue;
            }
            if matches!(name, "." | "..") || name.contains(['/', '\0']) {
                return Err(io::Error::other(format!(
                    "invalid folder name on KEEP line {}",
                    index + 1
                )));
            }
            names.insert(name.to_owned());
        }
        Ok(names)
    }

    pub fn archive(&self, name: &str) -> io::Result<File> {
        Ok(at::openat2(
            &self.dir,
            name,
            record::DIR_FLAGS,
            Mode::empty(),
            ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV,
        )?
        .into())
    }
}

pub fn archive_name(name: &str) -> bool {
    let stem = name.strip_suffix("-sm5low").unwrap_or(name);
    let mut parts = stem.splitn(3, '-');
    let valid_digits = |part: Option<&str>, len| {
        part.is_some_and(|part| part.len() == len && part.bytes().all(|byte| byte.is_ascii_digit()))
    };
    valid_digits(parts.next(), 8)
        && valid_digits(parts.next(), 6)
        && parts.next().is_some_and(|rev| {
            (1..=16).contains(&rev.len()) && rev.bytes().all(|byte| byte.is_ascii_alphanumeric())
        })
}

#[derive(Deserialize)]
struct Manifest {
    schema: String,
    version: u32,
    id: String,
    created_ms: i64,
}

fn read_manifest(dir: &File) -> io::Result<(Manifest, String)> {
    let bytes = record::read(dir, record::MANIFEST, false)?;
    let manifest: Manifest = serde_json::from_slice(&bytes)?;
    if manifest.schema != record::MANIFEST_SCHEMA
        || manifest.version != record::VERSION
        || !package_id(&manifest.id)
        || manifest.created_ms < 0
    {
        return Err(io::Error::other("invalid package manifest"));
    }
    Ok((manifest, format!("{:x}", Sha256::digest(&bytes))))
}

pub fn package_id(id: &str) -> bool {
    crate::package::check_id(id).is_ok()
}

pub fn stamped_id(id: &str, prefix: &str) -> bool {
    id.strip_prefix(prefix)
        .and_then(|text| text.split_once('-'))
        .is_some_and(|(time, nonce)| {
            time.parse::<u64>().is_ok()
                && time.bytes().all(|byte| byte.is_ascii_digit())
                && nonce.len() == 6
                && nonce.bytes().all(|byte| byte.is_ascii_hexdigit())
        })
}

pub fn needed(dir: &File) -> io::Result<bool> {
    match at::statat(dir, NEEDED, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(_) => Ok(true),
        Err(Errno::NOENT) => Ok(false),
        Err(error) => Err(error.into()),
    }
}

#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Candidate {
    pub name: String,
    pub reason: String,
    pub files: u64,
    pub bytes: u64,
    pub identity: Identity,
    pub manifest_sha256: String,
    created_ms: i64,
    tree_sha256: String,
}

#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Snapshot {
    pub keep_names: BTreeSet<String>,
    pub needed: BTreeSet<String>,
    pub newest: Vec<String>,
    pub kept: Vec<Classified>,
    pub candidates: Vec<Candidate>,
    pub foreign: Vec<Classified>,
    pub root_identity: Identity,
    pub root_listing_sha256: String,
}

#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Classified {
    pub name: String,
    pub reason: String,
}

impl Classified {
    fn new(name: String, reason: &str) -> Self {
        Self {
            name,
            reason: reason.into(),
        }
    }
}

struct Archive {
    name: String,
    manifest: Manifest,
    manifest_sha256: String,
    identity: Identity,
    needed: bool,
}

fn inspect(root: &Root, name: &str, stat: &Stat) -> io::Result<Archive> {
    if FileType::from_raw_mode(stat.st_mode) != FileType::Directory || !archive_name(name) {
        return Err(io::Error::other("entry is not a package archive"));
    }
    let dir = root.archive(name)?;
    let identity = Identity::of(&dir)?;
    if identity != Identity::from_stat(stat) {
        return Err(io::Error::other("archive directory changed"));
    }
    let (manifest, manifest_sha256) = read_manifest(&dir)?;
    Ok(Archive {
        name: name.into(),
        manifest,
        manifest_sha256,
        identity,
        needed: needed(&dir)?,
    })
}

fn entries(dir: &File, limit: Limit<'_>) -> io::Result<Vec<(Vec<u8>, Stat)>> {
    let mut entries = Vec::new();
    for entry in Dir::read_from(dir)? {
        limit.poll()?;
        let entry = entry?;
        let name = entry.file_name();
        if matches!(name.to_bytes(), b"." | b"..") {
            continue;
        }
        let stat = at::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)?;
        entries.push((name.to_bytes().to_vec(), stat));
    }
    entries.sort_unstable_by(|left, right| left.0.cmp(&right.0));
    Ok(entries)
}

fn hash_name(hash: &mut Sha256, name: &[u8]) {
    hash.update((name.len() as u64).to_le_bytes());
    hash.update(name);
}

fn hash_size_and_mtime(hash: &mut Sha256, stat: &Stat) {
    hash.update(stat.st_size.to_le_bytes());
    hash.update(stat.st_mtime.to_le_bytes());
    hash.update(stat.st_mtime_nsec.to_le_bytes());
}

fn listing_digest(entries: &[(Vec<u8>, Stat)]) -> String {
    let mut hash = Sha256::new();
    for (name, stat) in entries {
        hash_name(&mut hash, name);
        hash_size_and_mtime(&mut hash, stat);
    }
    format!("{:x}", hash.finalize())
}

fn measure(root: &Root, archive: Archive, limit: Limit<'_>) -> io::Result<Candidate> {
    let dir = root.archive(&archive.name)?;
    if Identity::of(&dir)? != archive.identity {
        return Err(io::Error::other("archive directory changed"));
    }
    let mut files = 0;
    let mut bytes = 0u64;
    let mut hash = Sha256::new();
    for (path, size) in list_tree(&root.path.join(&archive.name))? {
        limit.poll()?;
        // list_tree gives directories and zero-length files the same size. Open only a
        // descriptor for the entry itself to count non-directories and bind its metadata.
        let entry = at::openat2(
            &dir,
            &path,
            OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
            ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV,
        )?;
        let stat = at::fstat(&entry)?;
        let kind = FileType::from_raw_mode(stat.st_mode);
        if kind == FileType::RegularFile && u64::try_from(stat.st_size).ok() != Some(size) {
            return Err(io::Error::other("archive size changed during the walk"));
        }
        if kind != FileType::Directory {
            files += 1;
        }
        bytes = bytes
            .checked_add(size)
            .ok_or_else(|| io::Error::other("archive is too large"))?;
        hash_name(&mut hash, path.as_os_str().as_bytes());
        hash_size_and_mtime(&mut hash, &stat);
        hash.update(stat.st_mode.to_le_bytes());
        hash.update(stat.st_ino.to_le_bytes());
        hash.update(stat.st_ctime.to_le_bytes());
        hash.update(stat.st_ctime_nsec.to_le_bytes());
    }
    if Identity::of(&root.archive(&archive.name)?)? != archive.identity {
        return Err(io::Error::other("archive directory changed"));
    }
    Ok(Candidate {
        name: archive.name,
        reason: "outside the newest set, KEEP and NEEDED".into(),
        files,
        bytes,
        identity: archive.identity,
        manifest_sha256: archive.manifest_sha256,
        created_ms: archive.manifest.created_ms,
        tree_sha256: format!("{:x}", hash.finalize()),
    })
}

pub fn scan(root: &Root, keep_last: usize, limit: Limit<'_>) -> io::Result<Snapshot> {
    let direct_entries = entries(&root.dir, limit)?;
    let mut snapshot = Snapshot {
        keep_names: root.keep_names()?,
        needed: BTreeSet::new(),
        newest: Vec::new(),
        kept: Vec::new(),
        candidates: Vec::new(),
        foreign: Vec::new(),
        root_identity: Identity::of(&root.dir)?,
        root_listing_sha256: listing_digest(&direct_entries),
    };
    let mut archives = Vec::new();
    for (raw, stat) in direct_entries {
        limit.poll()?;
        let name = OsStr::from_bytes(&raw);
        let reason = match name.to_str() {
            None => "archive names require UTF-8",
            Some(_) if FileType::from_raw_mode(stat.st_mode) != FileType::Directory => {
                "archive entries must be real directories"
            }
            Some(name) if !archive_name(name) => "name is outside the package archive format",
            Some(name) => match inspect(root, name, &stat) {
                Ok(archive) => {
                    archives.push(archive);
                    continue;
                }
                Err(_) => "package manifest or archive directory is unavailable or invalid",
            },
        };
        let name = name
            .to_str()
            .map_or_else(|| format!("{name:?}"), str::to_owned);
        snapshot.foreign.push(Classified::new(name, reason));
    }
    archives.sort_unstable_by(|left, right| {
        (left.manifest.created_ms, &left.name).cmp(&(right.manifest.created_ms, &right.name))
    });
    let first_newest = archives.len().saturating_sub(keep_last);
    for (index, archive) in archives.into_iter().enumerate() {
        limit.poll()?;
        if archive.needed {
            snapshot.needed.insert(archive.name.clone());
        }
        let is_newest = index >= first_newest;
        if is_newest {
            snapshot.newest.push(archive.name.clone());
        }
        let reason = if archive.needed {
            Some("NEEDED marker")
        } else if snapshot.keep_names.contains(&archive.name) {
            Some("listed in KEEP")
        } else if is_newest {
            Some("among the newest packages")
        } else {
            None
        };
        if let Some(reason) = reason {
            snapshot.kept.push(Classified::new(archive.name, reason));
        } else {
            snapshot.candidates.push(measure(root, archive, limit)?);
        }
    }
    if listing_digest(&entries(&root.dir, limit)?) != snapshot.root_listing_sha256 {
        return Err(io::Error::other("archive root changed during the scan"));
    }
    Ok(snapshot)
}

pub fn verify_candidate(
    root: &Root,
    dir: &File,
    candidate: &Candidate,
    newest: &[String],
    limit: Limit<'_>,
) -> io::Result<()> {
    if Identity::of(dir)? != candidate.identity {
        return Err(io::Error::other("archive directory changed"));
    }
    let (_, manifest_sha256) = read_manifest(dir)?;
    if manifest_sha256 != candidate.manifest_sha256 {
        return Err(io::Error::other("package manifest changed"));
    }
    // The archives that put this candidate outside the newest set must still be newer.
    for name in newest {
        limit.poll()?;
        let newer = root.archive(name)?;
        let (manifest, _) = read_manifest(&newer)?;
        if (manifest.created_ms, name) <= (candidate.created_ms, &candidate.name) {
            return Err(io::Error::other("newest archives changed"));
        }
    }
    if root.keep_names()?.contains(&candidate.name) || needed(dir)? {
        return Err(io::Error::other("archive is protected"));
    }
    Ok(())
}

pub fn marker_folder(root: &Root, input: &str, limit: Limit<'_>) -> io::Result<(String, File)> {
    if archive_name(input) {
        let dir = root.archive(input)?;
        read_manifest(&dir)?;
        return Ok((input.into(), dir));
    }
    if !package_id(input) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a package ID or archive name",
        ));
    }
    let mut found = None;
    for (raw, stat) in entries(&root.dir, limit)? {
        limit.poll()?;
        let Ok(name) = std::str::from_utf8(&raw) else {
            continue;
        };
        if inspect(root, name, &stat).is_ok_and(|archive| archive.manifest.id == input) {
            if found.is_some() {
                return Err(io::Error::other(
                    "package ID matches multiple archives; use the archive name",
                ));
            }
            let dir = root.archive(name)?;
            if read_manifest(&dir)?.0.id != input {
                return Err(io::Error::other("package manifest changed"));
            }
            found = Some((name.into(), dir));
        }
    }
    found.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "package ID was not found in the archive root",
        )
    })
}
