//! Generate synthetic canaries and recognize them without retaining their values.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;
use rustix::fs::OFlags;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::out::{atomic_json, open_private};
use crate::shapes::CANARY_PATTERN;

const PREFIX: &str = "oxd_canary_";
const REGISTRY: &str = "canaries.json";
const STAGING: &str = ".canaries.json.tmp";
const MAX_ENTRIES: usize = 32;
const MAX_REGISTRY_BYTES: u64 = 8 * 1024;

static PATTERN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(CANARY_PATTERN).expect("valid canary pattern"));

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    pub name: String,
    /// Unix time in milliseconds.
    pub created_at: u64,
    pub(crate) sha256: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Found<'a> {
    Known(&'a str),
    Unknown,
}

/// A snapshot of the canary registry. Writers must hold the state directory lock
/// from loading the registry through saving changes.
#[derive(Default)]
pub struct Registry {
    entries: Vec<Entry>,
}

impl Registry {
    pub fn load(state: &Path) -> io::Result<Self> {
        let dir = File::open(state)?;
        let file = match open_private(&dir, REGISTRY, OFlags::RDONLY) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => return Err(error),
        };
        let mut bytes = Vec::new();
        file.take(MAX_REGISTRY_BYTES + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_REGISTRY_BYTES {
            return Err(invalid_registry());
        }
        let mut entries: Vec<Entry> =
            serde_json::from_slice(&bytes).map_err(|_| invalid_registry())?;
        let mut names = BTreeSet::new();
        let mut hashes = BTreeSet::new();
        if entries.len() > MAX_ENTRIES
            || !entries.iter().all(|entry| {
                valid_name(&entry.name)
                    && entry.sha256.len() == 64
                    && entry.sha256.bytes().all(lower_hex)
                    && names.insert(&entry.name)
                    && hashes.insert(&entry.sha256)
            })
        {
            return Err(invalid_registry());
        }
        entries.sort_unstable_by(|a, b| a.name.cmp(&b.name));
        Ok(Self { entries })
    }

    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    pub fn check_new(&self, name: &str) -> io::Result<()> {
        if !valid_name(name) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid canary name",
            ));
        }
        if self.entries.iter().any(|entry| entry.name == name) {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "canary name is already registered",
            ));
        }
        if self.entries.len() >= MAX_ENTRIES {
            return Err(io::Error::other(format!(
                "at most {MAX_ENTRIES} canaries can be registered"
            )));
        }
        Ok(())
    }

    /// Register a new canary and return the value to the caller once.
    pub fn create(&mut self, state: &Path, name: String, now: u64) -> io::Result<String> {
        self.check_new(&name)?;
        let mut random = [0u8; 16];
        getrandom::fill(&mut random).map_err(io::Error::other)?;
        let mut token = String::from(PREFIX);
        for byte in random {
            write!(token, "{byte:02x}").expect("write to string");
        }
        let sha256 = hash(&token);
        if self.entries.iter().any(|entry| entry.sha256 == sha256) {
            return Err(io::Error::other("could not generate a unique canary"));
        }
        let mut entries = self.entries.clone();
        entries.push(Entry {
            name,
            created_at: now,
            sha256,
        });
        entries.sort_unstable_by(|a, b| a.name.cmp(&b.name));
        self.save(state, entries)?;
        Ok(token)
    }

    pub fn remove(&mut self, state: &Path, name: &str) -> io::Result<bool> {
        let mut entries = self.entries.clone();
        entries.retain(|entry| entry.name != name);
        if entries.len() == self.entries.len() {
            return Ok(false);
        }
        self.save(state, entries)?;
        Ok(true)
    }

    fn save(&mut self, state: &Path, entries: Vec<Entry>) -> io::Result<()> {
        atomic_json(File::open(state)?, STAGING, REGISTRY, &entries)?;
        self.entries = entries;
        Ok(())
    }

    /// Scan for fixed-length, lowercase canary shapes. Results contain names or the
    /// unknown marker and never retain the matched text.
    pub fn find(&self, text: &str) -> Vec<Found<'_>> {
        PATTERN
            .find_iter(text)
            .map(|matched| {
                let sha256 = hash(matched.as_str());
                self.entries
                    .iter()
                    .find(|entry| entry.sha256 == sha256)
                    .map_or(Found::Unknown, |entry| Found::Known(&entry.name))
            })
            .collect()
    }
}

pub fn valid_name(name: &str) -> bool {
    (1..=32).contains(&name.len())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}

fn hash(token: &str) -> String {
    format!("{:x}", Sha256::digest(token.as_bytes()))
}

fn lower_hex(byte: u8) -> bool {
    byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)
}

fn invalid_registry() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "invalid Sentinel canary registry",
    )
}
