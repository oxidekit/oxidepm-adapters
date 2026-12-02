//! Check local paths and remote arguments before planning an action.

use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

use oxidepm_adapter_proto::text::has_control;

/// Check a local path against an existing directory, including every existing prefix.
///
/// The returned path retains any links that resolved inside the base. Use descriptor-based
/// operations when the filesystem could change between validation and use.
pub fn confine(base: &Path, candidate: &str) -> Result<PathBuf, String> {
    if candidate.is_empty() || candidate.contains('\0') {
        return Err("path is empty or contains NUL".into());
    }
    let base = absolute_without_parents(base).map_err(|error| error.to_string())?;
    let candidate = base.join(candidate);
    let candidate = absolute_without_parents(&candidate).map_err(|error| error.to_string())?;
    let relative = candidate
        .strip_prefix(&base)
        .map_err(|_| "path is outside the base directory")?;
    let canonical_base = fs::canonicalize(&base)
        .map_err(|error| format!("cannot resolve base directory: {error}"))?;
    if !canonical_base.is_dir() {
        return Err("base path must name a directory".into());
    }

    let mut prefix = base.clone();
    for part in relative.components() {
        prefix.push(part);
        match fs::symlink_metadata(&prefix) {
            Ok(_) => {
                let resolved = fs::canonicalize(&prefix)
                    .map_err(|error| format!("cannot resolve {}: {error}", prefix.display()))?;
                if !resolved.starts_with(&canonical_base) {
                    return Err("path resolves outside the base directory".into());
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => break,
            Err(error) => return Err(format!("cannot check {}: {error}", prefix.display())),
        }
    }
    Ok(candidate)
}

pub(crate) fn absolute_without_parents(path: &Path) -> io::Result<PathBuf> {
    if path.as_os_str().is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "path is empty"));
    }
    let mut absolute = if path.is_absolute() {
        PathBuf::new()
    } else {
        std::env::current_dir()?
    };
    for part in path.components() {
        match part {
            Component::ParentDir => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "path contains a parent directory component",
                ));
            }
            Component::CurDir => {}
            _ => absolute.push(part),
        }
    }
    Ok(absolute)
}

/// Check a normalised absolute remote path lexically against an absolute base.
pub fn confine_remote(base: &str, candidate: &str) -> Result<String, String> {
    if !normal_remote_path(base) || !normal_remote_path(candidate) {
        return Err("remote paths must be normalised, absolute, free of control characters and at most 1024 bytes".into());
    }
    if !Path::new(candidate).starts_with(base) {
        return Err("remote path is outside the base directory".into());
    }
    Ok(candidate.to_owned())
}

fn normal_remote_path(path: &str) -> bool {
    path.len() <= 1024
        && !has_control(path, false)
        && path.strip_prefix('/').is_some_and(|relative| {
            relative.is_empty()
                || relative
                    .split('/')
                    .all(|part| !matches!(part, "" | "." | ".."))
        })
}

/// Check an SSH host argument.
pub fn valid_host(host: &str) -> bool {
    !host.is_empty()
        && host.len() <= 253
        && !host.starts_with('-')
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._@:-".contains(&b))
}

/// Check a branch argument before quoting it for the remote command.
pub fn valid_branch(branch: &str) -> bool {
    !branch.is_empty()
        && !branch.starts_with('-')
        && !branch.contains("..")
        && !branch.chars().any(|c| c.is_whitespace() || c.is_control())
}
