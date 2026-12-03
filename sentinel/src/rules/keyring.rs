use std::io;
use std::path::Path;
use std::time::Duration;

use super::{sample, Observation};
use crate::dbus::{Client, Reply};
use crate::delta::{Engine, Key, Policy, Sample, Severity, Subject};

pub const BUS_ENV: &str = "OXIDEPM_SESSION_BUS";
const SUBJECT: &str = "secret-service";
const KIND: &str = "keyring";
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Locked,
    Unlocked,
    Absent,
    Unknown(Unknown),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unknown {
    BusNotConfigured,
    Error(io::ErrorKind),
}

impl State {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Locked => "locked",
            Self::Unlocked => "unlocked",
            Self::Absent => "absent",
            Self::Unknown(_) => "unknown",
        }
    }
}

pub async fn probe(path: Option<&Path>) -> State {
    let Some(path) = path else {
        return State::Unknown(Unknown::BusNotConfigured);
    };
    match tokio::time::timeout(PROBE_TIMEOUT, read_state(path)).await {
        Ok(Ok(state)) => state,
        Ok(Err(error)) => State::Unknown(Unknown::Error(error.kind())),
        Err(_) => State::Unknown(Unknown::Error(io::ErrorKind::TimedOut)),
    }
}

async fn read_state(path: &Path) -> io::Result<State> {
    let mut bus = Client::connect(path).await?;
    match bus.call("NameHasOwner", None).await? {
        Reply::Bool(false) => return Ok(State::Absent),
        Reply::Bool(true) => {}
        _ => return Err(io::ErrorKind::InvalidData.into()),
    }
    let Reply::ObjectPath(collection) = bus.call("ReadAlias", None).await? else {
        return Err(io::ErrorKind::InvalidData.into());
    };
    if collection == "/" {
        return Ok(State::Absent);
    }
    match bus.call("Get", Some(&collection)).await? {
        Reply::VariantBool(true) => Ok(State::Locked),
        Reply::VariantBool(false) => Ok(State::Unlocked),
        _ => Err(io::ErrorKind::InvalidData.into()),
    }
}

#[derive(Default)]
pub struct History {
    previous: Option<State>,
}

impl History {
    pub fn record(&mut self, state: State, now: u64) -> Reading {
        let previous = self.previous.replace(state);
        let detail = match state {
            State::Absent if matches!(previous, Some(State::Locked | State::Unlocked)) => {
                Some("the Secret Service stopped".into())
            }
            State::Unknown(Unknown::BusNotConfigured) => Some("bus not configured".into()),
            State::Unknown(Unknown::Error(kind)) => Some(format!("{kind:?}")),
            _ => None,
        };
        Reading {
            state,
            detail,
            evidence_id: format!("probe:{KIND}:{now}"),
        }
    }
}

pub struct Reading {
    pub state: State,
    pub detail: Option<String>,
    pub evidence_id: String,
}

impl Reading {
    pub fn observation(&self) -> Option<Observation> {
        let value = match self.state {
            State::Locked => 1,
            State::Absent => 2,
            State::Unlocked => return Some(clear()),
            // A failed check cannot establish or clear a warning.
            State::Unknown(_) => return None,
        };
        let mut warning = sample(SUBJECT, Severity::Warning, value, self.evidence_id.clone());
        warning.detail.clone_from(&self.detail);
        Some(Observation::host(KIND, SUBJECT, Some(warning)))
    }
}

fn observation_key() -> Key {
    Key {
        kind: KIND.into(),
        subject: Subject::Host(SUBJECT.into()),
    }
}

fn locked_sample<'a>(engine: &'a Engine, key: &Key, now: u64) -> Option<&'a Sample> {
    let item = engine.active_item(key, now)?;
    (item.sample.value.numeric() == Some(1)).then_some(&item.sample)
}

pub fn hook_detail(engine: &Engine, now: u64) -> Option<String> {
    locked_sample(engine, &observation_key(), now)?
        .detail
        .clone()
}

pub fn update_hook_detail(engine: &mut Engine, now: u64, policy: Policy, detail: String) {
    let key = observation_key();
    if let Some(mut sample) = locked_sample(engine, &key, now).cloned() {
        sample.detail = Some(detail);
        engine.observe(key, Some(sample), now, policy);
    }
}

pub fn clear() -> Observation {
    Observation::host(KIND, SUBJECT, None)
}
