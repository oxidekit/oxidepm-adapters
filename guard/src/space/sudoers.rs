use std::collections::BTreeSet;
use std::fmt::Write;
use std::path::Path;

use serde::Serialize;

use super::usage::MountStats;
use crate::config::{valid_path, Config};

const HEADER: &str = "\
# Guard btrfs sudoers rule
# Allows read-only btrfs counters for the named mounts and lane roots.
# Generated from the approved rule shape. Review with visudo -cf before installing.
# This rule offers no protection from agents that run as this user or can read the sudo password.
";

#[derive(Serialize)]
pub struct Candidate {
    pub sudoers: String,
    rules: Vec<Rule>,
}

#[derive(Serialize)]
struct Rule {
    name: String,
    kind: Kind,
    path: String,
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "kebab-case")]
enum Kind {
    Usage,
    DeviceStats,
    Compsize,
}

impl Kind {
    fn arguments(self) -> &'static str {
        match self {
            Self::Usage => "/usr/bin/btrfs filesystem usage -b",
            Self::DeviceStats => "/usr/bin/btrfs device stats",
            Self::Compsize => "/usr/bin/compsize -x -b",
        }
    }
}

pub fn generate(config: &Config, user: &str) -> Result<Candidate, String> {
    if !valid_user(user) {
        return Err("expected a plain user name (lowercase letters, digits, underscores or hyphens, starting with a letter or underscore)".into());
    }

    let mut rules = Vec::new();
    let space_mounts: BTreeSet<_> = config.space.values().map(|space| &space.mount).collect();
    for (name, path) in &config.mounts {
        if space_mounts.contains(name) || is_btrfs(path) {
            let path = literal_path(path)?;
            for kind in [Kind::Usage, Kind::DeviceStats] {
                rules.push(Rule {
                    name: name.clone(),
                    kind,
                    path: path.to_owned(),
                });
            }
        }
    }
    for (lane, settings) in &config.ledger.lanes {
        for (index, path) in settings.roots.iter().enumerate() {
            if is_btrfs(path) {
                let name = if settings.roots.len() == 1 {
                    lane.clone()
                } else {
                    format!("{lane}.{}", index + 1)
                };
                rules.push(Rule {
                    name,
                    kind: Kind::Compsize,
                    path: literal_path(path)?.to_owned(),
                });
            }
        }
    }

    let mut sudoers = HEADER.to_owned();
    for rule in &rules {
        writeln!(
            sudoers,
            "{user} ALL=(root) NOPASSWD: NOEXEC: {} {}",
            rule.kind.arguments(),
            rule.path
        )
        .expect("write to String");
    }
    Ok(Candidate { sudoers, rules })
}

fn valid_user(user: &str) -> bool {
    user.len() <= 32
        && user.starts_with(|ch: char| ch.is_ascii_lowercase() || ch == '_')
        && user
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"_-".contains(&b))
}

fn literal_path(path: &Path) -> Result<&str, String> {
    path.to_str()
        .filter(|text| {
            valid_path(path)
                && text
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"/._-".contains(&b))
        })
        .ok_or_else(|| format!("expected a literal absolute path for a sudo rule, got {path:?}"))
}

fn is_btrfs(path: &Path) -> bool {
    MountStats::read(path).is_ok_and(|stats| stats.is_btrfs())
}
