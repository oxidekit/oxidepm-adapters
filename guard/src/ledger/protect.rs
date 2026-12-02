//! Path and file identity rules for protected content.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::cache::path_sequences;

pub type FileId = (u64, u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Match {
    Path,
    Name,
    Directory,
}

impl Match {
    pub fn reason(self) -> &'static str {
        match self {
            Self::Path => "matches a protected path prefix",
            Self::Name => "contains a protected name",
            Self::Directory => "matches a protected directory by device and inode",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Protection {
    #[serde(with = "path_sequences")]
    paths: BTreeSet<PathBuf>,
    names: BTreeSet<OsString>,
    directories: BTreeSet<FileId>,
}

impl Protection {
    pub fn new(paths: &[PathBuf], names: &[String]) -> Self {
        let mut protection = Self::default();
        protection.refresh(paths, names);
        protection
    }

    /// Preserve previously observed identities and resolve the paths again against current disk state.
    pub(super) fn refresh(&mut self, paths: &[PathBuf], names: &[String]) {
        self.paths.extend(paths.iter().cloned());
        self.names.extend(names.iter().map(OsString::from));
        for path in self.paths.clone() {
            if let Some(resolved) = resolved_prefix(&path) {
                if let Ok(metadata) = fs::metadata(&resolved) {
                    if metadata.is_dir() {
                        self.directories.insert((metadata.dev(), metadata.ino()));
                    }
                }
                self.paths.insert(resolved);
            }
        }
    }

    /// Match a path whose ancestors are already being walked, using the entry's own identity.
    pub fn is_protected(&self, path: &Path, file_id: FileId) -> bool {
        self.entry_match(path, Some(file_id)).is_some()
    }

    pub(super) fn is_empty(&self) -> bool {
        self.paths.is_empty() && self.names.is_empty()
    }

    pub(super) fn has_descendant(&self, path: &Path) -> bool {
        self.paths
            .iter()
            .any(|configured| configured.starts_with(path))
    }

    pub(super) fn entry_match(&self, path: &Path, file_id: Option<FileId>) -> Option<Match> {
        if file_id.is_some_and(|id| self.directories.contains(&id)) {
            Some(Match::Directory)
        } else if !self.paths.is_empty() && path.ancestors().any(|p| self.paths.contains(p)) {
            Some(Match::Path)
        } else if !self.names.is_empty()
            && path.iter().any(|component| self.names.contains(component))
        {
            Some(Match::Name)
        } else {
            None
        }
    }

    /// Check an arbitrary path, including aliases of protected ancestors. The final entry is
    /// examined without following a symbolic link.
    pub fn check(&self, path: &Path) -> Option<Match> {
        let path: PathBuf = path.components().collect();
        self.check_with_id(&path, || file_id(&path))
    }

    pub(super) fn check_with_id(
        &self,
        path: &Path,
        entry_id: impl FnOnce() -> Option<FileId>,
    ) -> Option<Match> {
        if self.is_empty() {
            return None;
        }
        let id = (!self.directories.is_empty()).then(entry_id).flatten();
        if let Some(reason) = self.entry_match(path, id) {
            return Some(reason);
        }
        if let Some((parent, name)) = path.parent().zip(path.file_name()) {
            if let Some(resolved) = resolved_prefix(parent) {
                if let Some(reason) = self.entry_match(&resolved.join(name), id) {
                    return Some(reason);
                }
                if !self.directories.is_empty()
                    && resolved
                        .ancestors()
                        .filter_map(file_id)
                        .any(|id| self.directories.contains(&id))
                {
                    return Some(Match::Directory);
                }
            }
        }
        None
    }
}

fn file_id(path: &Path) -> Option<FileId> {
    let metadata = fs::symlink_metadata(path).ok()?;
    Some((metadata.dev(), metadata.ino()))
}

/// Resolve existing ancestors even when the final entry has not been created yet.
pub(super) fn resolved_prefix(path: &Path) -> Option<PathBuf> {
    path.ancestors().find_map(|prefix| {
        let resolved = fs::canonicalize(prefix).ok()?;
        let suffix = path.strip_prefix(prefix).ok()?;
        if suffix == Path::new("") {
            Some(resolved)
        } else {
            Some(resolved.join(suffix))
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn a_prefix_matches_whole_components() {
        let protection = Protection::new(&["/build/evidence".into()], &[]);
        assert_eq!(
            protection.check(Path::new("/build/evidence/record")),
            Some(Match::Path)
        );
        assert_eq!(protection.check(Path::new("/build/evidence-old")), None);
    }

    #[test]
    fn a_name_matches_at_each_depth() {
        let protection = Protection::new(&[], &["corpus".into()]);
        assert!(protection.is_protected(Path::new("/build/corpus/nested/item"), (0, 0)));
        assert!(!protection.is_protected(Path::new("/build/corpus-old/nested/item"), (0, 0)));
    }

    #[test]
    fn a_symlinked_parent_resolves_to_the_protected_directory_identity() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        let kept = real.join("evidence");
        fs::create_dir_all(&kept).unwrap();
        let alias = dir.path().join("alias");
        symlink(&real, &alias).unwrap();
        let protection = Protection::new(&[alias.join("evidence")], &[]);
        let id = file_id(&kept).unwrap();
        assert_eq!(protection.check(&kept), Some(Match::Directory));
        assert!(protection.is_protected(Path::new("/elsewhere"), id));
        assert_eq!(
            protection.check(&alias.join("evidence/item")),
            Some(Match::Path)
        );
        assert_eq!(protection.check(&kept.join("item")), Some(Match::Path));
    }

    #[test]
    fn an_explicit_symlink_path_protects_both_itself_and_its_target() {
        let dir = tempfile::tempdir().unwrap();
        let kept = dir.path().join("record");
        fs::write(&kept, b"record").unwrap();
        let link = dir.path().join("link");
        symlink(&kept, &link).unwrap();
        let protection = Protection::new(std::slice::from_ref(&link), &[]);
        assert_eq!(protection.check(&link), Some(Match::Path));
        assert_eq!(protection.check(&kept), Some(Match::Path));
    }

    #[test]
    fn a_missing_child_can_be_protected_through_a_symlinked_parent() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        fs::create_dir(&target).unwrap();
        let alias = dir.path().join("alias");
        symlink(&target, &alias).unwrap();
        let protection = Protection::new(&[alias.join("new/record")], &[]);
        assert_eq!(
            protection.check(&target.join("new/record")),
            Some(Match::Path)
        );
    }
}
