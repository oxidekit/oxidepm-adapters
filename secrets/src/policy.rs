use std::collections::{BTreeMap, BTreeSet};

use oxidepm_adapter_kit::scrub::{clean_line, digest_hex};
use oxidepm_core::validate::{check_app_name, check_tag};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::state::ReadError;
use crate::{Error, State};

const PURPOSE_CHARS: usize = 200;
const MAX_DEPENDANTS: usize = 16;
const MAX_DEPENDANT_CHARS: usize = 120;
const DEFAULT_ROTATE_LENGTH: usize = 32;
const MAX_ROTATE_LENGTH: usize = 128;

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Backend {
    Envfile,
    Pass,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Entry {
    pub backend: Backend,
    pub key: String,
    pub(crate) purpose: String,
    apps: Vec<String>,
    pub(crate) exec: Option<Vec<String>>,
    #[serde(default = "default_ttl")]
    pub(crate) ttl_secs: u32,
    #[serde(default = "default_max_uses")]
    pub(crate) max_uses: u32,
    #[serde(default = "default_min_length")]
    pub min_length: usize,
    #[serde(default)]
    dependants: Vec<String>,
    #[serde(default)]
    rotate_length: Option<usize>,
}

const fn default_ttl() -> u32 {
    600
}
const fn default_max_uses() -> u32 {
    1
}
const fn default_min_length() -> usize {
    8
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    secret: BTreeMap<String, Entry>,
}

pub struct Policy<'a> {
    pub(crate) state: &'a State,
    entries: BTreeMap<String, Entry>,
    digest: String,
}

#[derive(Clone, Copy)]
pub enum Target<'a> {
    App { name: &'a str, tags: &'a [&'a str] },
    Run,
}

impl<'a> Policy<'a> {
    pub fn load(state: &'a State) -> Result<Self, Error> {
        let bytes = state
            .read_private("policy.toml")
            .map_err(|error| match error {
                ReadError::Missing => Error::PolicyMissing,
                ReadError::File => Error::PolicyFile,
                ReadError::TooLarge => Error::PolicyTooLarge,
            })?;
        let text = std::str::from_utf8(&bytes).map_err(|_| Error::InvalidPolicy)?;
        let document: Document = toml::from_str(text).map_err(|_| Error::InvalidPolicy)?;
        if document.secret.is_empty()
            || !document
                .secret
                .iter()
                .all(|(name, entry)| valid_name(name) && entry.valid() && entry.allowed_exec(state))
        {
            return Err(Error::InvalidPolicy);
        }
        Ok(Self {
            state,
            entries: document.secret,
            digest: digest_hex(&bytes),
        })
    }

    pub fn digest(&self) -> &str {
        &self.digest
    }

    pub fn allows(&self, name: &str, purpose: &str, target: Target<'_>) -> bool {
        self.matching(name, purpose, target).is_some()
    }

    pub(crate) fn matching(&self, name: &str, purpose: &str, target: Target<'_>) -> Option<&Entry> {
        let entry = self.entries.get(name)?;
        if purpose != entry.purpose {
            return None;
        }
        let allowed = match target {
            Target::App { name, tags } => {
                check_app_name(name).is_ok()
                    && entry
                        .apps
                        .iter()
                        .any(|selector| match selector.strip_prefix('@') {
                            Some(tag) => tags.contains(&tag),
                            None => name == selector,
                        })
            }
            Target::Run => entry.exec.is_some(),
        };
        allowed.then_some(entry)
    }

    pub(crate) fn entry(&self, name: &str) -> Option<&Entry> {
        self.entries.get(name)
    }

    pub(crate) fn names(&self) -> impl Iterator<Item = &str> {
        self.entries.keys().map(String::as_str)
    }

    pub(crate) fn count(&self) -> usize {
        self.entries.len()
    }

    pub(crate) fn metadata(&self) -> Value {
        let entries = self
            .entries
            .iter()
            .map(|(name, entry)| {
                json!({
                    "name": name,
                    "purpose": clean_line(&entry.purpose, PURPOSE_CHARS),
                    "apps": entry.apps,
                    "ttl_secs": entry.ttl_secs,
                    "max_uses": entry.max_uses,
                    "min_length": entry.min_length,
                })
            })
            .collect::<Vec<_>>();
        json!({ "secrets": entries })
    }
}

pub(crate) fn valid_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

impl Entry {
    pub(crate) fn rotate_length(&self) -> Option<usize> {
        match self.rotate_length {
            Some(len) => Some(len),
            None if DEFAULT_ROTATE_LENGTH >= self.min_length => Some(DEFAULT_ROTATE_LENGTH),
            None if self.min_length <= MAX_ROTATE_LENGTH => Some(self.min_length),
            None => None,
        }
    }

    pub(crate) fn cleaned_dependants(&self) -> Vec<String> {
        self.dependants
            .iter()
            .map(|item| clean_line(item, MAX_DEPENDANT_CHARS))
            .collect()
    }

    fn allowed_exec(&self, state: &State) -> bool {
        self.exec
            .as_ref()
            .and_then(|argv| argv.first())
            .is_none_or(|program| crate::exec::allowed_in_policy(state, program))
    }

    fn valid(&self) -> bool {
        let mut selectors = BTreeSet::new();
        !matches!(self.purpose.trim(), "" | "*")
            && clean_line(&self.purpose, PURPOSE_CHARS) == self.purpose
            && !self.apps.is_empty()
            && self.apps.iter().all(|selector| {
                selectors.insert(selector)
                    && match selector.strip_prefix('@') {
                        Some(tag) => check_tag(tag).is_ok(),
                        None => check_app_name(selector).is_ok(),
                    }
            })
            && self.exec.as_deref().is_none_or(valid_exec)
            && (1..=3_600).contains(&self.ttl_secs)
            && (1..=1_000).contains(&self.max_uses)
            && self.min_length >= 6
            && self.dependants.len() <= MAX_DEPENDANTS
            && self.dependants.iter().all(|item| {
                (1..=MAX_DEPENDANT_CHARS).contains(&item.chars().count())
                    && !clean_line(item, MAX_DEPENDANT_CHARS).trim().is_empty()
            })
            && self
                .rotate_length
                .is_none_or(|len| len >= self.min_length && len <= MAX_ROTATE_LENGTH)
            && match self.backend {
                Backend::Envfile => envfile_key(&self.key).is_some(),
                Backend::Pass => {
                    self.key.len() <= 1024
                        && self
                            .key
                            .split('/')
                            .all(|part| valid_name(part) && !matches!(part, "." | ".."))
                }
            }
    }
}

pub(crate) fn envfile_key(key: &str) -> Option<(&str, &str)> {
    let (path, name) = key.split_once('#')?;
    let name_valid = name
        .as_bytes()
        .first()
        .is_some_and(|byte| byte.is_ascii_alphabetic() || *byte == b'_')
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_');
    (valid_absolute_path(path) && name_valid).then_some((path, name))
}

fn valid_exec(argv: &[String]) -> bool {
    let Some((program, args)) = argv.split_first() else {
        return false;
    };
    argv.len() <= 32
        && valid_absolute_path(program)
        && args.iter().all(|arg| {
            !arg.trim().is_empty()
                && arg.len() <= 1024
                && !arg.contains(['*', '?', '[', ']'])
                && clean_line(arg, 1024) == *arg
        })
}

fn valid_absolute_path(path: &str) -> bool {
    path.len() <= 1024
        && !path.contains(['*', '?', '[', ']'])
        && clean_line(path, 1024) == path
        && path
            .strip_prefix('/')
            .is_some_and(|path| path.split('/').all(|part| !matches!(part, "" | "." | "..")))
}
