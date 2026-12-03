use std::collections::BTreeSet;
use std::fs::File;
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};

use rustix::fs::{open, Mode, OFlags};
use serde::Deserialize;

const MAX_CONFIG_BYTES: u64 = 1024 * 1024;
const MAX_REPOS: usize = 64;

#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub repos: Vec<Repository>,
    pub poll_interval_secs: u32,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Repository {
    pub path: PathBuf,
    #[serde(default, deserialize_with = "label")]
    pub label: String,
}

fn label<'de, D: serde::Deserializer<'de>>(de: D) -> Result<String, D::Error> {
    let name = String::deserialize(de)?;
    if valid_label(&name) {
        Ok(name)
    } else {
        Err(serde::de::Error::custom("invalid repository label"))
    }
}

pub(crate) fn valid_label(name: &str) -> bool {
    (1..=48).contains(&name.len()) && name.bytes().all(label_char)
}

fn label_char(ch: u8) -> bool {
    ch.is_ascii_alphanumeric() || matches!(ch, b'.' | b'_' | b'-')
}

impl Default for Config {
    fn default() -> Self {
        Self {
            repos: Vec::new(),
            poll_interval_secs: 300,
        }
    }
}

impl Config {
    pub fn load(state: &Path) -> io::Result<Self> {
        let file = match open(
            state.join("config.toml"),
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(fd) => File::from(fd),
            Err(rustix::io::Errno::NOENT) => return Ok(Self::default()),
            Err(error) => return Err(error.into()),
        };
        if !file.metadata()?.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "expected a regular config.toml",
            ));
        }
        let mut text = String::new();
        file.take(MAX_CONFIG_BYTES + 1).read_to_string(&mut text)?;
        if text.len() as u64 > MAX_CONFIG_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "config.toml exceeds its size limit",
            ));
        }
        Self::parse(&text)
    }

    pub fn parse(text: &str) -> io::Result<Self> {
        let invalid = |detail| io::Error::new(io::ErrorKind::InvalidData, detail);
        let mut config: Self =
            toml::from_str(text).map_err(|_| invalid("invalid sentinel-scan config.toml"))?;
        if config.poll_interval_secs == 0 || config.repos.len() > MAX_REPOS {
            return Err(invalid(
                "set a positive poll interval and configure at most 64 repositories",
            ));
        }
        let mut paths = BTreeSet::new();
        let mut names = BTreeSet::new();
        for repo in &mut config.repos {
            if !repo.path.is_absolute()
                || repo
                    .path
                    .components()
                    .any(|part| part == Component::ParentDir)
                || repo
                    .path
                    .to_str()
                    .is_none_or(|path| path.chars().any(char::is_control))
            {
                return Err(invalid("repository paths must be absolute and contain neither parent components nor controls"));
            }
            if repo.label.is_empty() {
                repo.label = repo.path.file_name().map_or_else(
                    || "repo".into(),
                    |name| {
                        name.as_encoded_bytes()
                            .iter()
                            .take(48)
                            .map(|&ch| if label_char(ch) { ch as char } else { '_' })
                            .collect()
                    },
                );
            }
            if !paths.insert(&repo.path) || !names.insert(&repo.label) {
                return Err(invalid("repository labels and paths must be unique"));
            }
        }
        Ok(config)
    }
}
