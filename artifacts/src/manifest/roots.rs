use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use oxidepm_adapter_ledger::check_id;
use oxidepm_adapter_ledger::files::{invalid, PrivateDir};
use rustix::fs::OFlags;
use serde::de::DeserializeOwned;
use serde_json::json;

use crate::protect::{usage, Reply};

const MAX_ROOTS: usize = 32;
const ROOTS: &str = "roots.json";
const ROOTS_LOCK: &str = "roots.lock";
pub(super) const MANIFEST_LOCK: &str = "manifest.lock";

type Roots = BTreeMap<String, String>;

pub(super) fn add(state: &Path, cwd: &Path, name: &str, dry_run: bool) -> io::Result<Reply> {
    check_id(name)?;
    if !cwd.is_absolute() {
        return Err(usage("the working directory must be absolute"));
    }
    let cwd = cwd.canonicalize()?;
    if !cwd.is_dir() {
        return Err(usage("the working directory must be a directory"));
    }
    let path = cwd
        .to_str()
        .ok_or_else(|| usage("the working directory must be UTF-8"))?;
    let dir = manifests_dir(state, !dry_run)?;
    let lock = dir
        .as_ref()
        .map(|dir| lock_roots(dir, !dry_run))
        .transpose()?
        .flatten();
    let mut roots = read(dir.as_ref().filter(|_| lock.is_some()))?;
    if roots.contains_key(name) {
        return Err(usage(format!("artifact root {name} is already bound")));
    }
    if roots.values().any(|existing| existing == path) {
        return Err(usage("this directory is already bound to an artifact root"));
    }
    if roots.len() >= MAX_ROOTS {
        return Err(usage(format!("at most {MAX_ROOTS} roots are allowed")));
    }
    if !dry_run {
        let dir = dir.ok_or_else(|| invalid("manifest directory is missing"))?;
        let root = dir
            .child(name, true)?
            .ok_or_else(|| invalid("root state directory is missing"))?;
        self::lock(&root, MANIFEST_LOCK, true, true)?;
        root.sync()?;
        roots.insert(name.into(), path.into());
        dir.write_atomic(ROOTS, &serde_json::to_vec(&roots)?)?;
    }
    let verb = if dry_run { "Would bind" } else { "Bound" };
    Ok(Reply::ok(
        format!("{verb} {name} to {path:?}\n"),
        json!({"dry_run": dry_run, "root": {"name": name, "path": path}}),
    ))
}

pub(super) fn list(state: &Path) -> io::Result<Reply> {
    let dir = manifests_dir(state, false)?;
    let lock = dir
        .as_ref()
        .map(|dir| lock_roots(dir, false))
        .transpose()?
        .flatten();
    let roots = read(dir.as_ref().filter(|_| lock.is_some()))?;
    let mut text = String::new();
    let roots: Vec<_> = roots
        .iter()
        .map(|(name, path)| {
            let _ = writeln!(text, "{name}  {path:?}");
            json!({"name": name, "path": path})
        })
        .collect();
    if roots.is_empty() {
        text.push_str("No artifact roots.\n");
    }
    Ok(Reply::ok(text, json!({"roots": roots})))
}

fn manifests_dir(state: &Path, create: bool) -> io::Result<Option<PrivateDir>> {
    PrivateDir::open(state)?.child("manifests", create)
}

pub(super) fn select(
    state: &Path,
    cwd: &Path,
    name: &str,
    exact: bool,
) -> io::Result<(PathBuf, PathBuf, PrivateDir)> {
    check_id(name)?;
    let unknown = || usage(format!("unknown artifact root {name}"));
    let dir = manifests_dir(state, false)?.ok_or_else(unknown)?;
    let _lock = lock_roots(&dir, false)?.ok_or_else(unknown)?;
    let roots = read(Some(&dir))?;
    let root = PathBuf::from(roots.get(name).ok_or_else(unknown)?);
    if exact && cwd.as_os_str() != root.as_os_str() {
        return Err(usage("run this from the root directory"));
    }
    if !cwd.is_absolute() {
        return Err(usage("run this from inside the root"));
    }
    let cwd = cwd.canonicalize()?;
    let relative = cwd
        .strip_prefix(&root)
        .map_err(|_| usage("run this from inside the root"))?
        .to_path_buf();
    let dir = dir
        .child(name, false)?
        .ok_or_else(|| invalid("root state directory is missing"))?;
    Ok((root, relative, dir))
}

fn lock_roots(dir: &PrivateDir, write: bool) -> io::Result<Option<File>> {
    let lock = lock(dir, ROOTS_LOCK, write, write)?;
    if lock.is_none() && dir.file(ROOTS, OFlags::RDONLY)?.is_some() {
        // The first writer may have installed both files since the first open.
        return self::lock(dir, ROOTS_LOCK, false, false)?
            .map(Some)
            .ok_or_else(|| invalid("root list lock is missing"));
    }
    Ok(lock)
}

pub(crate) fn lock(
    dir: &PrivateDir,
    name: &str,
    exclusive: bool,
    create: bool,
) -> io::Result<Option<File>> {
    let mut flags = if exclusive {
        OFlags::RDWR
    } else {
        OFlags::RDONLY
    };
    if create {
        flags |= OFlags::CREATE;
    }
    let Some(file) = dir.file(name, flags)? else {
        return Ok(None);
    };
    if exclusive {
        file.lock()?;
    } else {
        file.lock_shared()?;
    }
    Ok(Some(file))
}

fn read(dir: Option<&PrivateDir>) -> io::Result<Roots> {
    let Some(dir) = dir else {
        return Ok(Roots::new());
    };
    let roots: Roots = read_json(dir, ROOTS, 1024 * 1024)?.unwrap_or_default();
    if roots.len() > MAX_ROOTS {
        return Err(invalid("too many artifact roots"));
    }
    let mut unique = BTreeSet::new();
    for (name, path) in &roots {
        check_id(name).map_err(invalid_root)?;
        if !Path::new(path).is_absolute() || path.contains('\0') || !unique.insert(path) {
            return Err(invalid("invalid artifact root path"));
        }
    }
    Ok(roots)
}

pub(crate) fn read_json<T: DeserializeOwned>(
    dir: &PrivateDir,
    name: &str,
    max_bytes: usize,
) -> io::Result<Option<T>> {
    let Some(file) = dir.file(name, OFlags::RDONLY)? else {
        return Ok(None);
    };
    let mut bytes = Vec::new();
    file.take((max_bytes + 1) as u64).read_to_end(&mut bytes)?;
    if bytes.len() > max_bytes {
        return Err(invalid(format!("{name} is too large")));
    }
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|error| invalid(format!("{name}: {error}")))
}

fn invalid_root(error: io::Error) -> io::Error {
    invalid(format!("invalid artifact root name ({error})"))
}
