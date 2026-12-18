//! Protected path rules: what a rule is, how a pattern is cleaned and how a path is matched.
//!
//! Everything in this module is pure. It never touches the file system.

use std::ffi::OsStr;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};

use globset::{GlobBuilder, GlobMatcher};
use oxidepm_adapter_ledger::journal::hash;
use serde::{Deserialize, Serialize};

pub const MAX_RULES: usize = 512;
pub const MAX_PATTERN_BYTES: usize = 1024;
pub const MAX_REASON_BYTES: usize = 256;
pub const MAX_OWNER_BYTES: usize = 32;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    pub id: String,
    pub pattern: String,
    pub reason: String,
    pub owner: String,
    pub added_at: u64,
}

impl Rule {
    pub fn new(pattern: &str, reason: &str, owner: &str, added_at: u64) -> io::Result<Self> {
        let pattern = clean_pattern(pattern)?;
        let rule = Self {
            id: rule_id(&pattern),
            pattern,
            reason: reason.into(),
            owner: owner.into(),
            added_at,
        };
        rule.validate()?;
        Ok(rule)
    }

    /// Check a rule read back from storage: the pattern must already be in its cleaned form
    /// and the id must belong to it.
    pub fn validate(&self) -> io::Result<()> {
        if clean_pattern(&self.pattern)? != self.pattern {
            return Err(bad("the pattern is not in its cleaned form"));
        }
        if self.id != rule_id(&self.pattern) {
            return Err(bad("the rule id does not belong to its pattern"));
        }
        check_reason(&self.reason)?;
        check_owner(&self.owner)?;
        Compiled::new(self).map(|_| ())
    }

    pub fn is_glob(&self) -> bool {
        has_wildcard(&self.pattern)
    }

    /// The text shown to the person who approves a removal. The approval service keeps at
    /// most 256 characters, so a long pattern is cut and tagged with the rule id. The
    /// approval digest still covers the whole rule.
    pub fn subject(&self) -> String {
        if self.pattern.len() <= 256 {
            return self.pattern.clone();
        }
        let cut = self.pattern.floor_char_boundary(200);
        format!("{}... [{}]", &self.pattern[..cut], self.id)
    }

    /// SHA-256 of the compact JSON of the rule.
    pub fn digest(&self) -> io::Result<String> {
        Ok(hash(&serde_json::to_vec(self)?))
    }
}

pub fn rule_id(pattern: &str) -> String {
    format!("r-{}", &hash(pattern.as_bytes())[..8])
}

pub fn valid_rule_id(id: &str) -> bool {
    id.strip_prefix("r-").is_some_and(|hex| {
        hex.len() == 8
            && hex
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

pub fn check_reason(reason: &str) -> io::Result<()> {
    if reason.trim().is_empty() {
        return Err(bad("a reason is required"));
    }
    if reason.len() > MAX_REASON_BYTES {
        return Err(bad(format!(
            "the reason is longer than {MAX_REASON_BYTES} bytes"
        )));
    }
    if reason.chars().any(char::is_control) {
        return Err(bad(
            "the reason must be one line without control characters",
        ));
    }
    Ok(())
}

pub fn check_owner(owner: &str) -> io::Result<()> {
    if owner.is_empty()
        || owner.len() > MAX_OWNER_BYTES
        || !owner
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    {
        return Err(bad(format!(
            "the owner must be 1 to {MAX_OWNER_BYTES} letters, digits, dots, hyphens or underscores"
        )));
    }
    Ok(())
}

pub(crate) fn has_wildcard(pattern: &str) -> bool {
    pattern.contains(['*', '?'])
}

/// Return the stored form of a pattern: an absolute path or a glob that starts with `/`,
/// without `.`, `..`, empty or trailing components. Only `*`, `**` and `?` are wildcards.
pub fn clean_pattern(raw: &str) -> io::Result<String> {
    if raw.is_empty() {
        return Err(bad("a pattern is required"));
    }
    if raw.len() > MAX_PATTERN_BYTES {
        return Err(bad(format!(
            "the pattern is longer than {MAX_PATTERN_BYTES} bytes"
        )));
    }
    if !raw.starts_with('/') {
        return Err(bad(
            "the pattern must be an absolute path or a glob that starts with /",
        ));
    }
    if raw.chars().any(char::is_control) {
        return Err(bad("the pattern must not contain control characters"));
    }
    if raw.contains(['[', ']', '{', '}', '\\']) {
        return Err(bad(
            "the pattern must not contain [ ] { } or a backslash; use ? for one unknown character",
        ));
    }
    let wildcard = has_wildcard(raw);
    let mut parts: Vec<&str> = Vec::new();
    for part in raw.split('/') {
        match part {
            "" | "." => {}
            ".." if wildcard => {
                return Err(bad("a glob must not contain .. components"));
            }
            ".." => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    // A trailing `**` adds nothing: a rule already covers everything below what it matches.
    let literal = |part: &&str| !part.bytes().all(|b| b == b'*' || b == b'?');
    if !parts.iter().any(literal) {
        return Err(bad(
            "the pattern is too broad: it needs at least one fixed path component",
        ));
    }
    while parts.last() == Some(&"**") {
        parts.pop();
    }
    let cleaned = format!("/{}", parts.join("/"));
    if cleaned.len() > MAX_PATTERN_BYTES {
        return Err(bad("the pattern is too long"));
    }
    Ok(cleaned)
}

/// Apply `.` and `..` textually and drop empty components. A relative input stays relative.
pub fn lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    let mut depth = 0usize;
    let absolute = path.is_absolute();
    if absolute {
        out.push("/");
    }
    for component in path.components() {
        match component {
            Component::Prefix(_) | Component::RootDir | Component::CurDir => {}
            Component::ParentDir => {
                if depth > 0 {
                    out.pop();
                    depth -= 1;
                } else if !absolute {
                    out.push("..");
                }
            }
            Component::Normal(name) => {
                out.push(name);
                depth += 1;
            }
        }
    }
    out
}

enum Kind {
    Components(Vec<Vec<u8>>),
    Glob(GlobMatcher),
    PrefixedGlob { prefix: PathBuf, glob: GlobMatcher },
}

/// A rule prepared for matching.
pub struct Compiled {
    kind: Kind,
}

impl Compiled {
    pub fn new(rule: &Rule) -> io::Result<Self> {
        if !rule.is_glob() {
            let parts = rule
                .pattern
                .split('/')
                .filter(|part| !part.is_empty())
                .map(|part| part.as_bytes().to_vec())
                .collect();
            return Ok(Self {
                kind: Kind::Components(parts),
            });
        }
        let glob = GlobBuilder::new(&rule.pattern)
            .literal_separator(true)
            .backslash_escape(false)
            .build()
            .map_err(|error| bad(format!("the glob is not valid: {error}")))?;
        Ok(Self {
            kind: Kind::Glob(glob.compile_matcher()),
        })
    }

    /// A rule that names exactly this path, whatever characters it contains.
    pub fn literal(path: &Path) -> Self {
        Self {
            kind: Kind::Components(names(&lexical(path)).map(<[u8]>::to_vec).collect()),
        }
    }

    /// A glob rule anchored at a resolved literal directory prefix, matching `tail_parts` beneath it.
    pub fn prefixed_glob(prefix: &Path, tail_parts: &[&str]) -> io::Result<Self> {
        let tail = format!("/{}", tail_parts.join("/"));
        let glob = GlobBuilder::new(&tail)
            .literal_separator(true)
            .backslash_escape(false)
            .build()
            .map_err(|error| bad(format!("the glob is not valid: {error}")))?;
        Ok(Self {
            kind: Kind::PrefixedGlob {
                prefix: lexical(prefix),
                glob: glob.compile_matcher(),
            },
        })
    }

    /// True when the path, or one of its parent directories, is what the rule names. Paths
    /// are compared by whole components, so `/a/b` does not cover `/a/bc`. The path is
    /// judged as given after removing `.` and `..` textually; a relative path never matches.
    pub fn matches(&self, path: &Path) -> bool {
        if !path.is_absolute() {
            return false;
        }
        let clean = lexical(path);
        match &self.kind {
            Kind::Components(parts) => {
                let mut names = names(&clean);
                parts
                    .iter()
                    .all(|part| names.next() == Some(part.as_slice()))
            }
            Kind::Glob(glob) => {
                let mut prefix = PathBuf::from("/");
                clean.components().skip(1).any(|component| {
                    prefix.push(component);
                    glob.is_match(&prefix)
                })
            }
            Kind::PrefixedGlob { prefix, glob } => {
                let Ok(rest) = clean.strip_prefix(prefix) else {
                    return false;
                };
                let mut current = PathBuf::from("/");
                rest.components().any(|component| {
                    current.push(component);
                    glob.is_match(&current)
                })
            }
        }
    }
}

fn names(path: &Path) -> impl Iterator<Item = &[u8]> {
    path.components().filter_map(|component| match component {
        Component::Normal(name) => Some(OsStr::as_bytes(name)),
        _ => None,
    })
}

fn bad(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patterns_are_cleaned_and_broad_ones_refused() {
        assert_eq!(clean_pattern("/a//b/./c/../d/").unwrap(), "/a/b/d");
        assert_eq!(clean_pattern("/a/b/**").unwrap(), "/a/b");
        assert_eq!(clean_pattern("/a/*/**").unwrap(), "/a/*");
        for pattern in [
            "",
            "a/b",
            "/",
            "/**",
            "/*",
            "/*/**",
            "/?/*",
            "/..",
            "/a/*/../b",
        ] {
            assert!(clean_pattern(pattern).is_err(), "{pattern:?}");
        }
    }
}
