use oxidepm_time::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::{read_strict_json, Source, SourceResponse, Sources, Unavailable, MAX_FILE_BYTES};

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Presence {
    schema: u8,
    generated_at: u64,
    stale_after_secs: Option<u64>,
    hosts: Vec<Host>,
    #[serde(skip_deserializing)]
    observed_at: u64,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Host {
    host: String,
    updated_at: u64,
    agents: Vec<Agent>,
    #[serde(skip_deserializing)]
    age_secs: u64,
    #[serde(skip_deserializing)]
    stale: bool,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Agent {
    agent: String,
    terminal: Option<String>,
    model: Option<String>,
    account_mask: Option<String>,
    identity_checked_at: Option<u64>,
    meter_pct: Option<u8>,
    state: State,
    last_output_at: Option<u64>,
    stuck: bool,
    #[serde(skip_deserializing)]
    identity_age_secs: Option<u64>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
enum State {
    Idle,
    Working,
    Waiting,
    Blocked,
    Unknown,
}

impl Sources {
    pub fn presence(&self, now: Timestamp) -> Result<Option<Value>, Unavailable> {
        let source = Source::Presence;
        let Some(fd) = self.open_file(source.json_filename().ok_or(Unavailable)?)? else {
            return Ok(None);
        };
        let (bytes, file) = read_strict_json(fd, MAX_FILE_BYTES)?;
        let mut data: Presence = serde_json::from_slice(&bytes).map_err(|_| Unavailable)?;
        if !data.valid() {
            return Err(Unavailable);
        }
        data.set_ages(
            now.unix_millis().max(0) as u64,
            self.stale_after_secs(source),
        );
        Ok(Some(json!(SourceResponse::new(
            true,
            self.stale_since_at(source, file.modified, now),
            data
        ))))
    }
}

impl Presence {
    fn valid(&self) -> bool {
        self.schema == 1
            && self
                .stale_after_secs
                .is_none_or(|limit| (30..=86_400).contains(&limit))
            && self.hosts.len() <= 16
            && self.hosts.iter().all(|host| {
                token(&host.host) && host.agents.len() <= 32 && host.agents.iter().all(Agent::valid)
            })
    }

    fn set_ages(&mut self, now_ms: u64, default_stale_after_secs: u64) {
        self.observed_at = now_ms;
        let stale_after_secs = self.stale_after_secs.unwrap_or(default_stale_after_secs);
        for host in &mut self.hosts {
            let age_ms = now_ms.saturating_sub(host.updated_at);
            host.age_secs = age_ms / 1000;
            host.stale = age_ms > stale_after_secs * 1000;
            for agent in &mut host.agents {
                agent.identity_age_secs = agent
                    .identity_checked_at
                    .map(|at| now_ms.saturating_sub(at) / 1000);
            }
        }
    }
}

impl Agent {
    fn valid(&self) -> bool {
        token(&self.agent)
            && self.terminal.as_deref().is_none_or(token)
            && self.model.as_deref().is_none_or(token)
            && self.account_mask.as_deref().is_none_or(mask)
            && self.meter_pct.is_none_or(|meter| meter <= 100)
    }
}

fn token(value: &str) -> bool {
    (1..=64).contains(&value.len())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._:-".contains(&byte))
}

fn mask(value: &str) -> bool {
    (1..=24).contains(&value.chars().count())
        && !value.contains('@')
        && value
            .split(|ch: char| !ch.is_alphanumeric())
            .all(|part| part.chars().count() <= 4)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[test]
    fn presence_ages_use_the_server_clock() {
        let state = tempfile::tempdir().unwrap();
        let sources = Sources::new(state.path().to_owned(), Default::default());
        let dir = state.path().join("sources");
        fs::create_dir(&dir).unwrap();
        let path = dir.join("presence.json");
        use std::os::unix::fs::PermissionsExt;
        fs::write(&path, include_str!("../../tests/fixtures/presence.json")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();

        let now = Timestamp::from_unix_millis(1_700_000_000_000).unwrap();
        let response = sources.presence(now).unwrap().unwrap();
        let host = &response["data"]["hosts"][0];
        assert_eq!(host["age_secs"], 700);
        assert_eq!(host["stale"], true);
        assert_eq!(host["agents"][0]["identity_age_secs"], 60);
        assert_eq!(response["data"]["observed_at"], 1_700_000_000_000_u64);
        assert!(host["agents"][1]["identity_age_secs"].is_null());

        let boundary = now - oxidepm_time::SignedDuration::from_secs(100);
        let read = |at| sources.presence(at).unwrap().unwrap()["data"]["hosts"][0].clone();
        assert_eq!(read(boundary)["stale"], false);
        assert_eq!(
            read(boundary + oxidepm_time::SignedDuration::from_millis(1))["stale"],
            true
        );
        assert_eq!(
            read(now - oxidepm_time::SignedDuration::from_secs(701))["age_secs"],
            0
        );

        let config = crate::config::parse("[sources.presence]\nstale_after_secs = 800").unwrap();
        let sources = Sources::new(state.path().to_owned(), config.sources);
        let read = || sources.presence(now).unwrap().unwrap()["data"]["hosts"][0].clone();
        assert_eq!(read()["stale"], false);
        let mut fixture: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        fixture["stale_after_secs"] = json!(600);
        fs::write(&path, fixture.to_string()).unwrap();
        assert_eq!(read()["stale"], true);
    }
}
