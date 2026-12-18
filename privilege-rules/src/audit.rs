use std::{collections::BTreeMap, fmt::Write, time::Duration};

use oxidepm_adapter_kit::state::StateDir;
use oxidepm_time::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::{
    generated::Generated,
    is_missing,
    receipt::Receipt,
    rule::{Config, Rules},
    Fault, MAX_STATE_BYTES, STATE,
};

const FILE: &str = "audit.json";
const CONFIG: &str = "audit-config.json";
const MIN_INTERVAL_MINUTES: u32 = 10;
const NOT_VISIBLE: &str =
    "installed file contents are not readable by this adapter; the audit relies on your attestation";
const INVALID_SETTINGS: Fault = (
    "invalid_audit_config",
    "Use an audit interval of at least 10 minutes and positive expiry and attestation thresholds.",
);

#[derive(Clone, Copy, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Settings {
    audit_interval_minutes: u32,
    attest_max_age_days: u32,
    expiring_soon_days: u32,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            audit_interval_minutes: 6 * 60,
            attest_max_age_days: 14,
            expiring_soon_days: 3,
        }
    }
}

impl Settings {
    pub(crate) fn load(state: &StateDir) -> Result<Self, Fault> {
        let settings: Self = match state.read_private(CONFIG, 4096) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|_| INVALID_SETTINGS)?,
            Err(error) if is_missing(&error) => Self::default(),
            Err(_) => return Err(INVALID_SETTINGS),
        };
        if settings.audit_interval_minutes < MIN_INTERVAL_MINUTES
            || settings.attest_max_age_days == 0
            || settings.expiring_soon_days == 0
        {
            return Err(INVALID_SETTINGS);
        }
        Ok(settings)
    }

    pub(crate) fn interval(self) -> Duration {
        Duration::from_secs(u64::from(self.audit_interval_minutes) * 60)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    NeverAttested,
    AttestationStale,
    Drift,
    RuleExpiredStillInstalled,
    ExpiringSoon,
}

impl Kind {
    fn message(self) -> &'static str {
        match self {
            Self::NeverAttested => "A checked file has no installation attestation.",
            Self::AttestationStale => "The last attestation is older than the configured limit.",
            Self::Drift => "The installed file is not the one the adapter generated, or the rules changed since you attested it.",
            Self::RuleExpiredStillInstalled => "Your attested copy still grants expired rules. Generate, approve and install a replacement, then attest its digest.",
            Self::ExpiringSoon => "These rules expire within the configured warning period.",
        }
    }
}

#[derive(Deserialize, Serialize)]
struct Item {
    first_seen: Timestamp,
    rules: Vec<String>,
}

impl Item {
    fn details(&self, kind: Kind, now: Timestamp) -> Value {
        json!({
            "kind": kind,
            "message": kind.message(),
            "first_seen": self.first_seen,
            "age_seconds": (now - self.first_seen).as_secs().max(0),
            "rules": self.rules,
        })
    }
}

#[derive(Default, Deserialize, Serialize)]
struct Audit {
    last_audit: Option<Timestamp>,
    items: BTreeMap<Kind, Item>,
    #[serde(default)]
    last_changes: Vec<Value>,
}

impl Audit {
    fn load(state: &StateDir) -> Result<Self, Fault> {
        match state.read_private(FILE, MAX_STATE_BYTES) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|_| STATE),
            Err(error) if is_missing(&error) => Ok(Self::default()),
            Err(_) => Err(STATE),
        }
    }

    fn save(&self, state: &StateDir) -> Result<(), Fault> {
        let bytes = serde_json::to_vec(self).map_err(|_| STATE)?;
        state.write_private(FILE, &bytes).map_err(|_| STATE)
    }

    fn update(
        &mut self,
        now: Timestamp,
        mut observations: BTreeMap<Kind, Vec<String>>,
    ) -> Vec<Value> {
        let mut changes = Vec::new();
        self.items.retain(|kind, item| {
            if let Some(rules) = observations.remove(kind) {
                let worsening = rules.len() > item.rules.len();
                item.rules = rules;
                if worsening {
                    changes.push(change("worsening", *kind, item, now));
                }
                true
            } else {
                changes.push(change("resolved", *kind, item, now));
                false
            }
        });
        for (kind, rules) in observations {
            let item = Item {
                first_seen: now,
                rules,
            };
            changes.push(change("new", kind, &item, now));
            self.items.insert(kind, item);
        }
        self.last_audit = Some(now);
        self.last_changes = changes.clone();
        changes
    }

    fn report(
        &self,
        now: Timestamp,
        receipt: &Receipt,
        changes: Vec<Value>,
        limited: bool,
    ) -> Value {
        json!({
            "last_audit": self.last_audit,
            "not_visible": NOT_VISIBLE,
            "generated_sha256": receipt.latest_generated().map(|file| &file.digest),
            "checked": receipt.checked,
            "attestation": receipt.attestation,
            "items": self.items.iter().map(|(kind, item)| item.details(*kind, now)).collect::<Vec<_>>(),
            "changes": changes,
            "rate_limited": limited,
        })
    }
}

fn change(transition: &str, kind: Kind, item: &Item, now: Timestamp) -> Value {
    let mut value = item.details(kind, now);
    value["transition"] = json!(transition);
    value
}

fn observe(
    now: Timestamp,
    settings: Settings,
    receipt: &Receipt,
    current: Option<&Generated>,
) -> BTreeMap<Kind, Vec<String>> {
    let mut items = BTreeMap::new();
    // A configured rule can be due soon even when there has been no installation.
    let mut expiry = current.map_or_else(BTreeMap::new, |file| file.rule_expiries.clone());
    if let Some(attestation) = &receipt.attestation {
        if now - attestation.at
            > SignedDuration::from_hours(i64::from(settings.attest_max_age_days) * 24)
        {
            items.insert(Kind::AttestationStale, Vec::new());
        }
        if receipt
            .latest_generated()
            .is_none_or(|file| file.digest != attestation.digest)
            || current.is_none_or(|file| file.digest != attestation.digest)
        {
            items.insert(Kind::Drift, Vec::new());
        }
        let mut expired = Vec::new();
        for (id, at) in &attestation.rule_expiries {
            if *at <= now {
                expired.push(id.clone());
            } else {
                expiry
                    .entry(id.clone())
                    .and_modify(|current| *current = (*current).min(*at))
                    .or_insert(*at);
            }
        }
        if !expired.is_empty() {
            items.insert(Kind::RuleExpiredStillInstalled, expired);
        }
    } else if receipt.checked.is_some() {
        items.insert(Kind::NeverAttested, Vec::new());
    }
    let horizon = SignedDuration::from_hours(i64::from(settings.expiring_soon_days) * 24);
    let soon: Vec<_> = expiry
        .into_iter()
        .filter_map(|(id, at)| (at - now <= horizon).then_some(id))
        .collect();
    if !soon.is_empty() {
        items.insert(Kind::ExpiringSoon, soon);
    }
    items
}

pub(crate) fn run(state: &StateDir, settings: Settings, now: Timestamp) -> Result<Value, Fault> {
    let mut audit = Audit::load(state)?;
    let receipt = Receipt::load(state)?;
    let interval = SignedDuration::from_mins(i64::from(MIN_INTERVAL_MINUTES));
    if audit
        .last_audit
        .is_some_and(|last| now >= last && now - last < interval)
    {
        return Ok(audit.report(now, &receipt, Vec::new(), true));
    }
    let current = Config::load(state)
        .and_then(|config| Generated::new(&config, &Rules::load(state)?, now, true))
        .ok();
    let mut observations = observe(now, settings, &receipt, current.as_ref());
    if current.is_none() {
        // Keep outstanding expiry warnings while the configured rules are unavailable.
        if let Some(prior) = audit.items.get(&Kind::ExpiringSoon) {
            let rules = observations.entry(Kind::ExpiringSoon).or_default();
            rules.extend(prior.rules.iter().cloned());
            rules.sort_unstable();
            rules.dedup();
        }
    }
    let changes = audit.update(now, observations);
    audit.save(state)?;
    Ok(audit.report(now, &receipt, changes, false))
}

pub(crate) fn status(state: &StateDir, now: Timestamp) -> Result<Value, Fault> {
    let audit = Audit::load(state)?;
    Ok(audit.report(
        now,
        &Receipt::load(state)?,
        audit.last_changes.clone(),
        false,
    ))
}

pub(crate) fn display(mut report: Value, show_changes: bool) -> Value {
    let last = report["last_audit"].as_str().unwrap_or("pending");
    let count = report["items"].as_array().map_or(0, Vec::len);
    let mut text =
        format!("Last audit: {last}\nActive audit items: {count}\nNot visible: {NOT_VISIBLE}");
    if report["rate_limited"] == true {
        text.push_str("\nAudit already ran in the last 10 minutes.");
    }
    let entries = if show_changes {
        &report["changes"]
    } else {
        &report["items"]
    };
    for item in entries.as_array().into_iter().flatten() {
        let transition = item["transition"]
            .as_str()
            .map_or(String::new(), |value| format!("{value} "));
        let kind = item["kind"].as_str().unwrap_or_default();
        let message = item["message"].as_str().unwrap_or_default();
        let age = item["age_seconds"].as_u64().unwrap_or_default();
        write!(text, "\n{transition}{kind} ({age}s): {message}").expect("write to string");
        let rules = item["rules"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>();
        if !rules.is_empty() {
            write!(text, " [{}]", rules.join(", ")).expect("write to string");
        }
    }
    report["display"] = json!(text);
    report
}
