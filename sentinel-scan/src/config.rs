use std::collections::BTreeSet;
use std::fs::File;
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};

use rustix::fs::{open, Mode, OFlags};
use serde::Deserialize;

const MAX_CONFIG_BYTES: u64 = 1024 * 1024;
const MAX_REPOS: usize = 64;
const MAX_CANARY_FILES: usize = 64;
const MAX_PASS_BYTES: u64 = 96 * 1024 * 1024;
const MAX_BLOB_BYTES: u64 = 1024 * 1024;

#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub repos: Vec<Repository>,
    pub poll_interval_secs: u32,
    pub leak: Leak,
    pub canary_files: Vec<CanaryFile>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Repository {
    pub path: PathBuf,
    #[serde(default, deserialize_with = "label")]
    pub label: String,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Leak {
    pub markers: Vec<String>,
    pub marker_case_insensitive: bool,
    pub max_commits_per_pass: usize,
    pub max_blob_bytes: u64,
    pub deadline_ms: u64,
    pub max_bytes_per_pass: u64,
}

impl Default for Leak {
    fn default() -> Self {
        Self {
            markers: Vec::new(),
            marker_case_insensitive: false,
            max_commits_per_pass: 500,
            max_blob_bytes: 256 * 1024,
            deadline_ms: 20_000,
            max_bytes_per_pass: 64 * 1024 * 1024,
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CanaryFile {
    pub path: PathBuf,
    pub canary: String,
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
            leak: Leak::default(),
            canary_files: Vec::new(),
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
        let leak = &config.leak;
        if !(1..=5_000).contains(&leak.max_commits_per_pass)
            || !(1..=MAX_BLOB_BYTES).contains(&leak.max_blob_bytes)
            || !(1..=MAX_PASS_BYTES).contains(&leak.max_bytes_per_pass)
            || leak.deadline_ms == 0
        {
            return Err(invalid("invalid leak scan limits"));
        }
        if leak.markers.len() > 64
            || leak.markers.iter().any(|marker| {
                marker.is_empty()
                    || marker.chars().count() > 128
                    || marker.chars().any(char::is_control)
            })
        {
            return Err(invalid(
                "configure at most 64 nonempty markers of up to 128 characters each",
            ));
        }
        let mut watched_paths = BTreeSet::new();
        if config.canary_files.len() > MAX_CANARY_FILES
            || config.canary_files.iter().any(|file| {
                !absolute_path(&file.path)
                    || !oxidepm_adapter_sentinel::canary::valid_name(&file.canary)
                    || !watched_paths.insert(&file.path)
            })
        {
            return Err(invalid(
                "configure up to 64 canary files with unique absolute paths and valid canary names",
            ));
        }
        let mut paths = BTreeSet::new();
        let mut names = BTreeSet::new();
        for repo in &mut config.repos {
            if !absolute_path(&repo.path) {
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

fn absolute_path(path: &Path) -> bool {
    path.is_absolute()
        && !path.components().any(|part| part == Component::ParentDir)
        && path
            .to_str()
            .is_some_and(|path| !path.chars().any(char::is_control))
}
