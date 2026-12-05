use std::fs::OpenOptions;
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use chrono::{DateTime, FixedOffset};
use rustix::fs::OFlags;
use serde::Deserialize;

const CONFIG_CAP: u64 = 128 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Config {
    #[serde(rename = "repo")]
    repos: Vec<Repo>,
    pub handoff: Option<Handoff>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Repo {
    pub name: String,
    pub path: PathBuf,
    #[serde(default = "default_base")]
    pub base: String,
    #[serde(default)]
    pub frozen: Vec<String>,
    #[serde(default)]
    pub ceilings: Vec<Ceiling>,
    pub total_max_lines: Option<u64>,
    #[serde(default)]
    pub author_allow: Vec<String>,
    pub date_min: Option<DateTime<FixedOffset>>,
    pub date_max: Option<DateTime<FixedOffset>>,
    #[serde(default = "default_bundle_size")]
    pub max_bundle_bytes: u64,
    #[serde(default)]
    pub bundle_gates: BundleGates,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Handoff {
    pub dir: PathBuf,
}

#[derive(Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum BundleGates {
    #[default]
    Fail,
    Warn,
}

fn default_bundle_size() -> u64 {
    50 * 1024 * 1024
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Ceiling {
    pub glob: String,
    pub max_lines: u64,
}

fn default_base() -> String {
    "origin/main".into()
}

impl Config {
    pub fn load(state: &Path) -> Result<Self, String> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32)
            .open(state.join("repo.toml"))
            .map_err(|e| format!("cannot open repo.toml: {e}"))?;
        let metadata = file.metadata().map_err(|e| e.to_string())?;
        if !metadata.is_file() || metadata.len() > CONFIG_CAP {
            return Err("repo.toml must be a regular file of at most 128 KiB".into());
        }
        let mut contents = String::new();
        file.take(CONFIG_CAP + 1)
            .read_to_string(&mut contents)
            .map_err(|e| format!("cannot read repo.toml: {e}"))?;
        if contents.len() as u64 > CONFIG_CAP {
            return Err("repo.toml exceeds 128 KiB".into());
        }
        let config: Self =
            toml::from_str(&contents).map_err(|e| format!("repo.toml: {}", e.message()))?;
        Ok(config)
    }

    pub fn repo(&self, name: &str) -> Result<&Repo, String> {
        let mut matching = self.repos.iter().filter(|r| r.name == name);
        let repo = matching
            .next()
            .ok_or("repository name is not configured in repo.toml")?;
        if matching.next().is_some() {
            return Err("repository name appears more than once in repo.toml".into());
        }
        Ok(repo)
    }
}
