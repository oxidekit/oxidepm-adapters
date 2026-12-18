use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};

use gix_hash::ObjectId;
use rustix::fs::{Dir, FileType};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::confine::Opener;

const CONFIG_LIMIT: usize = 1024 * 1024;
const REFS_LIMIT: usize = 256 * 1024;
const FILES_LIMIT: usize = 4096;

#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct Remote {
    pub label: String,
    urls: Vec<RemoteUrl>,
    push_urls: Vec<RemoteUrl>,
}

impl Remote {
    pub fn same_urls(&self, other: &Self) -> bool {
        self.urls == other.urls && self.push_urls == other.push_urls
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
struct RemoteUrl {
    address: Option<String>,
    digest: String,
}

impl RemoteUrl {
    fn new(value: &str) -> Self {
        Self {
            address: public_address(value)
                .filter(|address| address.len() <= 256 && !address.chars().any(char::is_control)),
            digest: digest(value.as_bytes()),
        }
    }
}

fn public_address(value: &str) -> Option<String> {
    if value.contains("://") {
        let url = url::Url::parse(value).ok()?;
        let host = url.host_str()?;
        return Some(match url.port() {
            Some(port) => format!("{host}:{port}{}", url.path()),
            None => format!("{host}{}", url.path()),
        });
    }
    let (authority, path) = value.split_once(':')?;
    let host = authority.rsplit('@').next()?;
    if host.is_empty()
        || !host
            .bytes()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, b'.' | b'-'))
    {
        return None;
    }
    let path = path.split(['?', '#']).next()?;
    Some(format!("{host}/{}", path.trim_start_matches('/')))
}

pub fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

pub struct Metadata<'a, O> {
    root: &'a O,
    git: PathBuf,
    common: PathBuf,
}

impl<'a, O: Opener> Metadata<'a, O> {
    pub fn open(root: &'a O, roots: impl Iterator<Item = &'a O>) -> io::Result<Self> {
        let dot_git = Path::new(".git");
        match root.open_dir(dot_git) {
            Ok(_) => {
                return Ok(Self {
                    root,
                    git: dot_git.into(),
                    common: dot_git.into(),
                })
            }
            Err(error) if error.kind() == io::ErrorKind::NotADirectory => {}
            Err(error) => return Err(error),
        }
        let pointer = text(root.open_file(dot_git)?, 4096)?;
        let target = pointer
            .trim_end_matches(['\r', '\n'])
            .strip_prefix("gitdir: ")
            .filter(|target| !target.is_empty() && !target.chars().any(char::is_control))
            .ok_or_else(|| invalid("invalid Git directory pointer"))?;
        // Resolve parent components lexically. The descriptor-relative open below still
        // rejects links in the selected root, including links in the pointer's target.
        let path = root.root().join(target);
        let mut target = PathBuf::from("/");
        for part in path.components() {
            match part {
                Component::Normal(name) => target.push(name),
                Component::ParentDir => {
                    target.pop();
                }
                _ => {}
            }
        }
        // Standard linked worktrees put their private logs under worktrees/NAME
        // and the shared configuration and tracking refs in its parent Git directory.
        let common = target
            .parent()
            .filter(|parent| parent.ends_with("worktrees"))
            .and_then(Path::parent)
            .unwrap_or(&target);
        let root = roots
            .filter(|root| common.starts_with(root.root()))
            .max_by_key(|root| root.root().components().count())
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "Git directory is outside the configured roots",
                )
            })?;
        let git = target
            .strip_prefix(root.root())
            .expect("confined Git directory");
        let common = common
            .strip_prefix(root.root())
            .expect("confined common directory");
        root.open_dir(git)?;
        Ok(Self {
            root,
            git: git.into(),
            common: common.into(),
        })
    }

    pub fn identity(&self) -> String {
        digest(
            self.root
                .root()
                .join(&self.git)
                .as_os_str()
                .as_encoded_bytes(),
        )
    }

    pub fn remotes(&self) -> io::Result<BTreeMap<String, Remote>> {
        let config = text(
            self.root.open_file(&self.common.join("config"))?,
            CONFIG_LIMIT,
        )?;
        let mut result = BTreeMap::<String, Remote>::new();
        let mut active = None;
        let mut urls = 0;
        for line in config.lines() {
            let line = uncomment(line).trim();
            if line.starts_with('[') {
                active = remote_section(line)?;
                if let Some(name) = &active {
                    result.entry(name.clone()).or_default();
                    if result.len() > 256 {
                        return Err(invalid("too many Git remotes"));
                    }
                }
            } else if let Some(remote) = active.as_ref().and_then(|name| result.get_mut(name)) {
                if let Some((key, value)) = line.split_once('=') {
                    if key.trim().eq_ignore_ascii_case("url") {
                        remote.urls.push(RemoteUrl::new(&git_value(value.trim())?));
                        urls += 1;
                    } else if key.trim().eq_ignore_ascii_case("pushurl") {
                        remote
                            .push_urls
                            .push(RemoteUrl::new(&git_value(value.trim())?));
                        urls += 1;
                    }
                }
            }
        }
        if urls > 1024 {
            return Err(invalid("too many Git remote URLs"));
        }
        Ok(result)
    }

    pub fn diff_tips(&self) -> io::Result<(Option<ObjectId>, Vec<ObjectId>)> {
        let mut packed = BTreeMap::new();
        if let Some(file) = self.optional(Path::new("packed-refs"))? {
            for line in text(file, REFS_LIMIT)?.lines() {
                if line.starts_with(['#', '^']) || line.is_empty() {
                    continue;
                }
                let (id, name) = line
                    .split_once(' ')
                    .ok_or_else(|| invalid("invalid packed Git reference"))?;
                let id = ObjectId::from_hex(id.as_bytes())
                    .map_err(|_| invalid("invalid Git object id"))?;
                packed.insert(PathBuf::from(name), id);
                if packed.len() > FILES_LIMIT {
                    return Err(invalid("too many packed Git references"));
                }
            }
        }
        let head = text(self.root.open_file(&self.git.join("HEAD"))?, 4096)?;
        let head = self.resolve_ref(&head, &packed)?;
        let mut tips = Vec::new();
        if let Some(head) = head {
            tips.push(head);
        }
        let tracking = Path::new("refs/remotes");
        let mut refs = packed
            .keys()
            .filter(|name| name.starts_with(tracking))
            .cloned()
            .collect::<std::collections::BTreeSet<_>>();
        refs.extend(self.files(tracking)?);
        if refs.len() > FILES_LIMIT {
            return Err(invalid("too many remote-tracking references"));
        }
        for path in refs {
            if let Some(id) = self.ref_at(&path, &packed)? {
                if tips.first().is_some_and(|tip| tip.kind() != id.kind()) {
                    return Err(invalid("inconsistent Git object id formats"));
                }
                tips.push(id);
            }
        }
        Ok((head, tips))
    }

    fn ref_at(
        &self,
        path: &Path,
        packed: &BTreeMap<PathBuf, ObjectId>,
    ) -> io::Result<Option<ObjectId>> {
        match self.optional(path)? {
            Some(file) => self.resolve_ref(&text(file, 4096)?, packed),
            None => Ok(packed.get(path).copied()),
        }
    }

    fn resolve_ref(
        &self,
        value: &str,
        packed: &BTreeMap<PathBuf, ObjectId>,
    ) -> io::Result<Option<ObjectId>> {
        let mut value = value.to_owned();
        for _ in 0..8 {
            let content = value.trim_end_matches(['\r', '\n']);
            let Some(target) = content.strip_prefix("ref: ") else {
                return ObjectId::from_hex(content.as_bytes())
                    .map(Some)
                    .map_err(|_| invalid("invalid Git object id"));
            };
            let path = Path::new(target);
            if !target.starts_with("refs/")
                || target.chars().any(char::is_control)
                || !path
                    .components()
                    .all(|part| matches!(part, Component::Normal(_)))
            {
                return Err(invalid("invalid symbolic Git reference"));
            }
            match self.optional(path)? {
                Some(file) => value = text(file, 4096)?,
                None => return Ok(packed.get(path).copied()),
            }
        }
        Err(invalid("too many symbolic Git references"))
    }

    pub fn object_file(&self, relative: &Path) -> io::Result<File> {
        self.root
            .open_file(&self.common.join("objects").join(relative))
    }

    pub fn pack_indexes(&self) -> io::Result<Vec<PathBuf>> {
        Ok(self
            .files(Path::new("objects/pack"))?
            .into_iter()
            .filter(|path| path.extension().is_some_and(|ext| ext == "idx"))
            .map(|path| {
                path.strip_prefix("objects")
                    .expect("object directory")
                    .to_owned()
            })
            .collect())
    }

    pub fn tracking_refs(&self) -> io::Result<Vec<PathBuf>> {
        let root = Path::new("refs/remotes");
        let mut refs = Vec::new();
        for path in self.files(root)? {
            let Some(file) = self.optional(&path)? else {
                continue;
            };
            if object_id(text(file, 4096)?.trim()) {
                refs.push(path.strip_prefix(root).expect("tracking ref prefix").into());
            }
        }
        if let Some(file) = self.optional(Path::new("packed-refs"))? {
            if file.metadata()?.len() <= REFS_LIMIT as u64 {
                for line in text(file, REFS_LIMIT)?.lines() {
                    if let Some((id, path)) = line.split_once(' ') {
                        if object_id(id) {
                            if let Some(relative) = path.strip_prefix("refs/remotes/") {
                                refs.push(PathBuf::from(relative));
                            }
                        }
                    }
                }
            }
        }
        Ok(refs)
    }

    pub fn logs(&self) -> io::Result<Vec<PathBuf>> {
        let mut files = self.files(Path::new("logs/refs/remotes"))?;
        files.push(PathBuf::from("logs/HEAD"));
        Ok(files)
    }

    pub fn log(
        &self,
        path: &Path,
        prior: Option<&Cursor>,
        first_scan: bool,
    ) -> io::Result<Option<Log>> {
        self.optional(path)?
            .map(|file| read_log(file, prior, first_scan))
            .transpose()
    }

    fn optional(&self, path: &Path) -> io::Result<Option<File>> {
        let parent = if path == Path::new("logs/HEAD") {
            &self.git
        } else {
            &self.common
        };
        match self.root.open_file(&parent.join(path)) {
            Ok(file) => Ok(Some(file)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn files(&self, root: &Path) -> io::Result<Vec<PathBuf>> {
        let mut files = Vec::new();
        let mut dirs = vec![root.to_path_buf()];
        let mut count = 0;
        while let Some(relative) = dirs.pop() {
            let dir = match self.root.open_dir(&self.common.join(&relative)) {
                Ok(dir) => dir,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            for entry in Dir::read_from(dir)? {
                let entry = entry?;
                let name = entry.file_name().to_bytes();
                if matches!(name, b"." | b"..") {
                    continue;
                }
                count += 1;
                if count > FILES_LIMIT {
                    return Err(invalid("Git tracking metadata exceeds the entry limit"));
                }
                let path = relative.join(std::ffi::OsStr::from_bytes(name));
                match entry.file_type() {
                    FileType::Directory => dirs.push(path),
                    FileType::RegularFile => files.push(path),
                    FileType::Unknown => match self.root.open_dir(&self.common.join(&path)) {
                        Ok(_) => dirs.push(path),
                        Err(error) if error.kind() == io::ErrorKind::NotADirectory => {
                            files.push(path)
                        }
                        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                        Err(error) => return Err(error),
                    },
                    _ => {}
                }
            }
        }
        files.sort();
        Ok(files)
    }
}

fn object_id(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|ch| ch.is_ascii_hexdigit())
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn text(file: File, limit: usize) -> io::Result<String> {
    let mut bytes = Vec::new();
    file.take((limit + 1) as u64).read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        return Err(invalid("Git metadata exceeds its size limit"));
    }
    String::from_utf8(bytes).map_err(|_| invalid("Git metadata is not UTF-8"))
}

fn uncomment(line: &str) -> &str {
    let mut quoted = false;
    let mut escaped = false;
    for (index, ch) in line.char_indices() {
        if escaped {
            escaped = false;
        } else {
            match ch {
                '\\' => escaped = true,
                '"' => quoted = !quoted,
                '#' | ';' if !quoted => return &line[..index],
                _ => {}
            }
        }
    }
    line
}

fn remote_section(section: &str) -> io::Result<Option<String>> {
    let Some(body) = section
        .strip_prefix('[')
        .and_then(|body| body.strip_suffix(']'))
    else {
        return Err(invalid("invalid Git configuration section"));
    };
    let trimmed = body.trim();
    if let Some((kind, value)) = trimmed.split_once(char::is_whitespace) {
        let value = value.trim();
        if kind.eq_ignore_ascii_case("remote") && value.starts_with('"') && value.ends_with('"') {
            return git_value(value).map(Some);
        }
        return Ok(None);
    }
    if let Some((kind, subsection)) = trimmed.split_once('.') {
        if kind.eq_ignore_ascii_case("remote") && !subsection.is_empty() {
            return Ok(Some(subsection.to_ascii_lowercase()));
        }
    }
    Ok(None)
}

fn git_value(value: &str) -> io::Result<String> {
    let mut result = String::new();
    let mut chars = value.chars();
    let mut quoted = false;
    while let Some(ch) = chars.next() {
        match ch {
            '"' => quoted = !quoted,
            '\\' => result.push(match chars.next() {
                Some(n @ ('"' | '\\')) => n,
                Some('n') => '\n',
                Some('t') => '\t',
                Some('b') => '\x08',
                _ => return Err(invalid("invalid Git configuration escape")),
            }),
            ch => result.push(ch),
        }
    }
    if quoted {
        return Err(invalid("unterminated Git configuration value"));
    }
    Ok(result)
}

#[derive(Debug, Default, Clone, Deserialize, Serialize)]
pub struct Cursor {
    offset: u64,
    line: u64,
    anchor: String,
}

pub struct Log {
    pub cursor: Cursor,
    pub pushes: Vec<u64>,
    pub gap: bool,
}

fn read_log(mut file: File, prior: Option<&Cursor>, first_scan: bool) -> io::Result<Log> {
    let length = file.metadata()?.len();
    let start = length.saturating_sub(REFS_LIMIT as u64);
    file.seek(SeekFrom::Start(start))?;
    let mut tail = Vec::new();
    file.take(REFS_LIMIT as u64).read_to_end(&mut tail)?;
    let mut offset = start;
    let mut line = 0u64;
    let mut pushes = Vec::new();
    let mut tail_pushes = Vec::new();
    let mut cursor = Cursor::default();
    let mut continuing = prior.is_none_or(|old| old.offset == 0);
    for bytes in tail.split_inclusive(|&ch| ch == b'\n') {
        offset += bytes.len() as u64;
        if !bytes.ends_with(b"\n") {
            continue;
        }
        let anchor = digest(bytes);
        let previous = prior.is_some_and(|old| old.offset == offset && old.anchor == anchor);
        // A matching saved record also proves that the tail started on its boundary.
        if start != 0 && offset == start + bytes.len() as u64 && !previous {
            continue;
        }
        line = line.saturating_add(1);
        if previous {
            line = prior.expect("matching cursor").line;
        }
        if !first_scan {
            if let Some(index) = bytes.iter().position(|&ch| ch == b'\t') {
                if bytes[index + 1..].starts_with(b"update by push") {
                    if continuing {
                        pushes.push(line);
                    } else {
                        tail_pushes.push(line);
                    }
                }
            }
        }
        continuing |= previous;
        cursor = Cursor {
            offset,
            line,
            anchor,
        };
    }
    let gap = !continuing;
    if gap {
        pushes = tail_pushes;
    }
    if gap && cursor.offset == 0 {
        // Retain the old position until a complete record is available.
        cursor = prior.cloned().unwrap_or_default();
    }
    Ok(Log {
        cursor,
        pushes,
        gap,
    })
}
