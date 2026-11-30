//! Compare observations with the last recorded alert. All times come from the caller.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Warning,
    Critical,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum Transition {
    New,
    Worsening,
    Resolved,
}

impl Transition {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::New => "NEW",
            Self::Worsening => "WORSENING",
            Self::Resolved => "RESOLVED",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
pub struct Key {
    pub kind: String,
    pub subject: Subject,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(untagged)]
pub enum Subject {
    App(u32),
    Host(String),
}

impl Key {
    pub fn id(&self) -> String {
        match &self.subject {
            Subject::App(id) => format!("{}:{id}", self.kind),
            Subject::Host(name) => format!("{}:{name}", self.kind),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct Sample {
    pub label: String,
    pub severity: Severity,
    pub value: Reading,
    pub evidence_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Reading {
    Unknown,
    #[serde(untagged)]
    Value(u64),
}

impl Reading {
    pub fn numeric(self) -> Option<u64> {
        match self {
            Self::Unknown => None,
            Self::Value(value) => Some(value),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct Item {
    pub id: String,
    #[serde(flatten)]
    pub key: Key,
    #[serde(flatten)]
    pub sample: Sample,
    pub first_seen: u64,
    pub last_seen: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Feedback {
    Resolved,
    Wrong,
}

#[derive(Clone, Copy)]
pub struct Policy {
    pub debounce_ms: u64,
    pub rate_limit_ms: u64,
    pub value_step: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct Timed {
    pub expires_at: u64,
    pub notify: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct Alert {
    pub transition: Transition,
    pub item: Item,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
struct Pending {
    transition: Transition,
    since: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
struct Track {
    item: Item,
    present: bool,
    feedback: Option<Feedback>,
    published: Option<Sample>,
    last_sent: Option<u64>,
    pending: Option<Pending>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    timed: Option<Timed>,
}

impl Track {
    fn candidate(&self, policy: Policy) -> Option<Transition> {
        let notify = self.timed.is_none_or(|timed| timed.notify);
        match (
            &self.published,
            self.present && self.feedback.is_none() && notify,
        ) {
            (Some(_), false) => Some(Transition::Resolved),
            (None, true) => Some(Transition::New),
            (Some(previous), true)
                if self.item.sample.severity > previous.severity
                    || self.item.sample.value.numeric().is_some_and(|value| {
                        previous.value.numeric().is_none_or(|baseline| {
                            value.saturating_sub(baseline) >= policy.value_step.max(1)
                        })
                    }) =>
            {
                Some(Transition::Worsening)
            }
            _ => None,
        }
    }

    fn reconsider(&mut self, now: u64, policy: Policy) {
        self.pending = self.candidate(policy).map(|transition| {
            self.pending
                .filter(|prior| prior.transition == transition)
                .unwrap_or(Pending {
                    transition,
                    since: now,
                })
        });
    }

    fn rate_deadline(&self, policy: Policy) -> u64 {
        self.last_sent
            .map_or(0, |at| at.saturating_add(policy.rate_limit_ms))
    }

    fn deadline(&self, policy: Policy) -> Option<u64> {
        let pending = self.pending?;
        let debounce = if self.feedback == Some(Feedback::Resolved) {
            0
        } else {
            policy.debounce_ms
        };
        Some(
            pending
                .since
                .saturating_add(debounce)
                .max(self.rate_deadline(policy)),
        )
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct Engine {
    tracks: BTreeMap<String, Track>,
}

impl Engine {
    pub fn observe(&mut self, key: Key, sample: Option<Sample>, now: u64, policy: Policy) {
        let id = key.id();
        if let Some(sample) = sample {
            if let Some(track) = self.tracks.get_mut(&id) {
                track.item.sample = sample;
                track.item.last_seen = now.max(track.item.last_seen);
                if !track.present && track.published.is_none() {
                    track.item.first_seen = track.item.last_seen;
                }
                track.present = true;
                track.reconsider(now, policy);
            } else {
                self.tracks.insert(
                    id.clone(),
                    Track {
                        item: Item {
                            id,
                            key,
                            sample,
                            first_seen: now,
                            last_seen: now,
                        },
                        present: true,
                        feedback: None,
                        published: None,
                        last_sent: None,
                        pending: Some(Pending {
                            transition: Transition::New,
                            since: now,
                        }),
                        timed: None,
                    },
                );
            }
        } else if let Some(track) = self.tracks.get_mut(&id) {
            track.present = false;
            track.feedback = None;
            track.reconsider(now, policy);
        }
    }

    pub fn observe_timed(
        &mut self,
        key: Key,
        sample: Sample,
        now: u64,
        policy: Policy,
        timed: Timed,
    ) {
        let id = key.id();
        self.observe(key, Some(sample), now, policy);
        let track = self.tracks.get_mut(&id).expect("observed item");
        track.timed = Some(timed);
        track.reconsider(now, policy);
    }

    pub fn due(&mut self, now: u64, policy: Policy) -> Vec<Alert> {
        let mut alerts = Vec::new();
        self.tracks.retain(|_, track| {
            if track.present && track.timed.is_some_and(|timed| timed.expires_at <= now) {
                track.present = false;
                track.feedback = None;
                track.reconsider(now, policy);
            }
            if let Some(pending) = track.pending.filter(|_| {
                track
                    .deadline(policy)
                    .is_some_and(|deadline| now >= deadline)
            }) {
                track.last_sent = Some(now);
                track.published =
                    (pending.transition != Transition::Resolved).then(|| track.item.sample.clone());
                track.pending = None;
                alerts.push(Alert {
                    transition: pending.transition,
                    item: track.item.clone(),
                });
            }
            track.present || track.published.is_some() || now < track.rate_deadline(policy)
        });
        alerts
    }

    pub fn deadline(&self, policy: Policy) -> Option<u64> {
        self.tracks
            .values()
            .flat_map(|track| {
                let expires = track
                    .timed
                    .filter(|_| track.present)
                    .map(|timed| timed.expires_at);
                [track.deadline(policy), expires].into_iter().flatten()
            })
            .min()
    }

    pub fn items(&self) -> impl Iterator<Item = (&Item, Option<Feedback>)> {
        self.tracks
            .values()
            .filter(|track| track.present)
            .map(|track| (&track.item, track.feedback))
    }

    pub fn feedback(&mut self, id: &str, feedback: Feedback, now: u64, policy: Policy) -> bool {
        let Some(track) = self.tracks.get_mut(id).filter(|t| t.present) else {
            return false;
        };
        track.feedback = Some(feedback);
        if feedback == Feedback::Wrong {
            track.published = None;
        }
        track.reconsider(now, policy);
        true
    }
}
