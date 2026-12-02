use std::io;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::protect::usage;

const MAX_PATH_BYTES: usize = 1024;

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(super) enum Kind {
    Log,
    Build,
    Package,
    Evidence,
    Report,
    #[default]
    Other,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProofClass {
    BotProven,
    #[default]
    Compiled,
    Unit,
    Integration,
    Container,
    PlayerSeen,
    OwnerSeen,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Row {
    pub path: String,
    pub sha256: String,
    pub size: u64,
    pub kind: Kind,
    pub lane: String,
    pub created: u64,
    pub retention_class: String,
    pub proof_class: ProofClass,
    pub protected: bool,
    pub note: Option<String>,
}

impl Row {
    pub fn validate(&self) -> io::Result<()> {
        if normalize_path(&self.path)? != self.path || !valid_hash(&self.sha256) {
            return Err(usage("invalid artifact path or SHA-256"));
        }
        token(&self.lane, "lane", 64)?;
        token(&self.retention_class, "retention class", 32)?;
        check_note(self.note.as_deref())
    }
}

pub(crate) fn valid_hash(hash: &str) -> bool {
    hash.len() == 64
        && hash
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

pub(crate) fn token(value: &str, label: &str, limit: usize) -> io::Result<()> {
    if value.is_empty()
        || value.len() > limit
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
    {
        return Err(usage(format!(
            "{label} must be 1 to {limit} ASCII letters, digits, dots, hyphens or underscores"
        )));
    }
    Ok(())
}

pub(super) fn check_note(note: Option<&str>) -> io::Result<()> {
    if note.is_some_and(|note| {
        note.len() > 120
            || note
                .chars()
                .any(|ch| ch.is_control() || matches!(ch, '\u{2028}' | '\u{2029}'))
    }) {
        return Err(usage(
            "a note must be one line of at most 120 bytes without control characters",
        ));
    }
    Ok(())
}

pub(crate) fn normalize_path(raw: &str) -> io::Result<String> {
    if raw.len() > MAX_PATH_BYTES {
        return Err(usage(format!(
            "a path must be at most {MAX_PATH_BYTES} bytes"
        )));
    }
    if raw.contains('\0') || raw.split('/').any(|part| matches!(part, "" | "..")) {
        return Err(usage(
            "a path must be relative, without empty or .. components",
        ));
    }
    let path = raw
        .split('/')
        .filter(|part| *part != ".")
        .collect::<Vec<_>>()
        .join("/");
    if path.is_empty() {
        return Err(usage("a path must name a file"));
    }
    Ok(path)
}

pub(super) fn root_relative(cwd: &Path, raw: &str) -> io::Result<String> {
    let path = cwd.join(normalize_path(raw)?);
    let path = path
        .to_str()
        .ok_or_else(|| usage("the path must be UTF-8"))?;
    normalize_path(path)
}
