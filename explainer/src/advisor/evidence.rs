use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use oxidepm_adapter_sentinel::delta::{Key, Subject};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::Value;

use super::{EvidenceId, KnowledgeBase, Pattern, Suggestion};
use crate::build::{bundle_token, sent_records};
use crate::model::{is_sentinel_item_id, token_ok, Error, Transition, MAX_TOKEN};
use crate::BundleStore;
// Input is passed as argv, so its encoded JSON also has to fit through the daemon relay.
pub const MAX_INPUT_BYTES: usize = 100 * 1024;
const MAX_SUGGESTIONS: usize = 16;
const MS_PER_DAY: u64 = 86_400_000;
const NS_PER_MS: i128 = 1_000_000;

/// Structured evidence for one invocation at a fixed clock time.
pub struct Evidence {
    now: u64,
    audit: BTreeMap<(String, u64), (i128, bool)>,
    invalid_audit_rows: usize,
    sent: BTreeMap<(String, u64), Option<SentEvent>>,
    invalid_sent_rows: usize,
}

#[derive(Serialize)]
pub struct Advice<'a> {
    suggestions: Vec<Suggestion<'a>>,
    invalid_audit_rows: usize,
    invalid_sent_rows: usize,
    omitted_suggestions: usize,
}

impl Evidence {
    pub fn at(now_ms: u64) -> Self {
        Self {
            now: now_ms,
            audit: BTreeMap::new(),
            invalid_audit_rows: 0,
            sent: BTreeMap::new(),
            invalid_sent_rows: 0,
        }
    }

    pub fn add_audit(&mut self, input: &str) -> Result<(), &'static str> {
        if input.len() > MAX_INPUT_BYTES {
            return Err("advice accepts at most 100 KiB of input");
        }
        if input.trim_start().starts_with('[') {
            let rows: Vec<Value> =
                serde_json::from_str(input).map_err(|_| "expected an audit JSON array")?;
            for row in rows {
                self.audit_row(Some(row));
            }
        } else {
            for line in input.lines().map(str::trim).filter(|line| !line.is_empty()) {
                self.audit_row(serde_json::from_str(line).ok());
            }
        }
        Ok(())
    }

    fn audit_row(&mut self, row: Option<Value>) {
        let Some(row) = row.and_then(parse_object::<AuditRow>) else {
            self.invalid_audit_rows += 1;
            return;
        };
        if row.phase != "decision" || row.dry_run {
            return;
        }
        let class = row.actor.as_ref().and_then(|actor| actor["class"].as_str());
        let (Some(op), Some(decision), Some(class)) = (row.op, row.decision, class) else {
            self.invalid_audit_rows += 1;
            return;
        };
        if op != "restart" || decision != "allow" || class != "human" {
            return;
        }
        let Some(at) = row.ts.as_deref().and_then(audit_time) else {
            self.invalid_audit_rows += 1;
            return;
        };
        let Some(seq) = row.seq.filter(|seq| *seq > 0) else {
            self.invalid_audit_rows += 1;
            return;
        };
        let mut has_valid_target = false;
        let mut has_invalid_target = false;
        for target in row.targets {
            let Some(name) = target["name"].as_str().filter(|name| audit_app(name)) else {
                has_invalid_target = true;
                continue;
            };
            has_valid_target = true;
            if at <= (i128::from(self.now) * NS_PER_MS, false) {
                let latest = self.audit.entry((name.to_owned(), seq)).or_insert(at);
                *latest = (*latest).max(at);
            }
        }
        if !has_valid_target || has_invalid_target {
            self.invalid_audit_rows += 1;
        }
    }

    pub fn recommend<'a>(&self, kb: &'a KnowledgeBase) -> Advice<'a> {
        let mut advice = Advice {
            suggestions: Vec::new(),
            invalid_audit_rows: self.invalid_audit_rows,
            invalid_sent_rows: self.invalid_sent_rows,
            omitted_suggestions: 0,
        };
        let mut rules: Vec<_> = kb.rules().iter().collect();
        rules.sort_unstable_by(|a, b| (&a.0.adapter, &a.0.id).cmp(&(&b.0.adapter, &b.0.id)));
        for rule in rules {
            let mut groups = BTreeMap::<Option<&str>, Count>::new();
            let oldest = self
                .now
                .saturating_sub(u64::from(rule.0.window_days) * MS_PER_DAY);
            if rule.0.pattern == Pattern::ManualRestart {
                for ((app, seq), &at) in &self.audit {
                    if at >= (i128::from(oldest) * NS_PER_MS, false) {
                        let group = groups.entry(Some(app)).or_default();
                        group.events += 1;
                        group.evidence.insert(EvidenceId(format!("audit:{seq}")));
                    }
                }
            } else {
                for ((_, first_seen), event) in &self.sent {
                    let Some(event) = event else {
                        continue;
                    };
                    if *first_seen >= oldest && event.group.pattern == rule.0.pattern {
                        let group = groups.entry(event.group.app.as_deref()).or_default();
                        group.events += 1;
                        group.evidence.extend(event.evidence.iter().cloned());
                    }
                }
            }
            for (app, group) in groups {
                if group.events < rule.0.threshold || group.evidence.is_empty() {
                    continue;
                }
                if advice.suggestions.len() == MAX_SUGGESTIONS {
                    advice.omitted_suggestions += 1;
                    continue;
                }
                if let Some(mut suggestion) =
                    Suggestion::try_new(rule, group.events, group.evidence.into_iter().collect())
                {
                    suggestion.app = app.map(str::to_owned);
                    advice.suggestions.push(suggestion);
                }
            }
        }
        advice
    }
}

#[derive(Default)]
struct Count {
    events: u32,
    evidence: BTreeSet<EvidenceId>,
}

#[derive(Deserialize)]
struct AuditRow {
    phase: String,
    seq: Option<u64>,
    ts: Option<String>,
    actor: Option<Value>,
    op: Option<String>,
    decision: Option<String>,
    #[serde(default)]
    targets: Vec<Value>,
    #[serde(default)]
    dry_run: bool,
}

fn parse_object<T: DeserializeOwned>(value: Value) -> Option<T> {
    if !value.is_object() {
        return None;
    }
    serde_json::from_value(value).ok()
}

fn audit_app(name: &str) -> bool {
    token_ok(name, MAX_TOKEN, false)
        && !name.contains(['.', ':'])
        && !name.starts_with('-')
        && !name.bytes().all(|b| b.is_ascii_digit())
        && !name.eq_ignore_ascii_case("all")
}

fn audit_time(text: &str) -> Option<(i128, bool)> {
    use toml::value::{Datetime, Offset};

    // An offset datetime uses RFC 3339 fields. Convert its civil date to Unix days
    // and retain the fractional part for comparisons at both window boundaries.
    let datetime: Datetime = text.parse().ok()?;
    let (date, time, offset) = (datetime.date?, datetime.time?, datetime.offset?);
    let minutes_east = match offset {
        Offset::Z => 0,
        Offset::Custom { minutes } => i64::from(minutes),
    };
    let year = i64::from(date.year);
    let days_before_year = |year: i64| {
        let y = year - 1;
        365 * y + y.div_euclid(4) - y.div_euclid(100) + y.div_euclid(400)
    };
    let month_starts = [0, 31, 59, 90, 120, 151, 181, 212, 243, 273, 304, 334];
    let leap_day =
        i64::from(date.month > 2 && year % 4 == 0 && (year % 100 != 0 || year % 400 == 0));
    let days = days_before_year(year) - days_before_year(1970)
        + month_starts[usize::from(date.month) - 1]
        + i64::from(date.day)
        - 1
        + leap_day;
    let seconds = days * 86_400
        + i64::from(time.hour) * 3600
        + (i64::from(time.minute) - minutes_east) * 60
        + i64::from(time.second);
    // The parser truncates fractions past nanoseconds. A remaining nonzero
    // digit still places the record strictly after the truncated timestamp.
    let subnanosecond = text
        .as_bytes()
        .get(19..)
        .and_then(|s| s.strip_prefix(b"."))
        .is_some_and(|s| {
            s.iter()
                .take_while(|b| b.is_ascii_digit())
                .skip(9)
                .any(|&b| b != b'0')
        });
    Some((
        i128::from(seconds) * 1_000_000_000 + i128::from(time.nanosecond),
        subnanosecond,
    ))
}

#[derive(Deserialize)]
struct SentRow {
    transition: Option<String>,
    item: Option<SentItem>,
}

#[derive(Deserialize)]
struct SentItem {
    id: String,
    #[serde(flatten)]
    key: Key,
    first_seen: u64,
    #[serde(default)]
    evidence_ids: Vec<String>,
}

#[derive(Clone, PartialEq, Eq)]
struct SentGroup {
    pattern: Pattern,
    app: Option<String>,
}

struct SentEvent {
    group: SentGroup,
    evidence: BTreeSet<EvidenceId>,
}

impl Pattern {
    fn from_kind(kind: &str) -> Option<Self> {
        match kind {
            "crash_loop" => Some(Self::CrashLoopRepeat),
            "unhealthy" => Some(Self::UnhealthyRepeat),
            "disk" => Some(Self::DiskFloorRepeat),
            _ => None,
        }
    }
}

impl Evidence {
    pub fn add_sent(&mut self, input: &str) -> Result<(), &'static str> {
        if input.len() > MAX_INPUT_BYTES {
            return Err("advice accepts at most 100 KiB of input");
        }
        let rows: Vec<Value> =
            sent_records(input).map_err(|_| "expected a JSON list of sent sentinel records")?;
        for row in rows {
            let Some(row) = parse_object::<SentRow>(row) else {
                self.invalid_sent_rows += 1;
                continue;
            };
            if row.transition.as_deref() != Some("NEW") {
                continue;
            }
            let Some(item) = row.item else {
                self.invalid_sent_rows += 1;
                continue;
            };
            let Some(pattern) = Pattern::from_kind(&item.key.kind) else {
                continue;
            };
            let app = match &item.key.subject {
                Subject::App(id) if pattern != Pattern::DiskFloorRepeat => {
                    Some(format!("app:{id}"))
                }
                Subject::Host(_) if pattern == Pattern::DiskFloorRepeat => None,
                _ => {
                    self.invalid_sent_rows += 1;
                    continue;
                }
            };
            if !is_sentinel_item_id(&item.id) || item.id != item.key.id() {
                self.invalid_sent_rows += 1;
                continue;
            }
            self.new_item(
                (bundle_token(&item.id), item.first_seen),
                SentGroup { pattern, app },
                &item.evidence_ids,
            );
        }
        Ok(())
    }

    pub fn add_retained(&mut self, state: &Path) -> Result<(), Error> {
        let bundles = BundleStore::recent_read_only(state)?;
        for item in bundles.into_iter().flat_map(|bundle| bundle.items) {
            if item.transition != Some(Transition::New) {
                continue;
            }
            let Some(pattern) = Pattern::from_kind(&item.kind) else {
                continue;
            };
            let app = (pattern != Pattern::DiskFloorRepeat).then_some(item.app);
            self.new_item(
                (bundle_token(&item.id), item.first_seen),
                SentGroup { pattern, app },
                &item.evidence_ids,
            );
        }
        Ok(())
    }

    fn new_item(&mut self, identity: (String, u64), group: SentGroup, ids: &[String]) {
        if identity.1 > self.now {
            return;
        }
        let event = self.sent.entry(identity).or_insert_with(|| {
            Some(SentEvent {
                group: group.clone(),
                evidence: BTreeSet::new(),
            })
        });
        if let Some(prior) = event {
            if prior.group == group {
                prior
                    .evidence
                    .extend(ids.iter().filter_map(|id| EvidenceId::parse(id)));
            } else {
                // Conflicting classifications of the same occurrence cannot support advice.
                *event = None;
            }
        }
    }
}

impl Advice<'_> {
    pub fn render(&self) -> String {
        use std::fmt::Write as _;

        let mut text = String::new();
        for suggestion in &self.suggestions {
            write!(
                text,
                "{}: {} {} in {} days (threshold {})",
                suggestion.adapter,
                suggestion.count,
                suggestion.pattern.label(),
                suggestion.window_days,
                suggestion.threshold
            )
            .expect("write to string");
            if let Some(app) = &suggestion.app {
                write!(text, ", app {app}").expect("write to string");
            }
            writeln!(text, "\n  {}", suggestion.why).expect("write to string");
            if let Some(link) = &suggestion.docs {
                writeln!(text, "  {link}").expect("write to string");
            }
            write!(
                text,
                "  Evidence ({}/{}):",
                suggestion.evidence_ids.len(),
                suggestion.evidence_total
            )
            .expect("write to string");
            for id in &suggestion.evidence_ids {
                write!(text, " {}", id.0).expect("write to string");
            }
            text.push('\n');
        }
        if text.is_empty() {
            text.push_str("No suggestion. Nothing in the supplied evidence reaches a threshold.\n");
        }
        if self.omitted_suggestions > 0 {
            writeln!(
                text,
                "{} further suggestions omitted.",
                self.omitted_suggestions
            )
            .expect("write to string");
        }
        if self.invalid_audit_rows + self.invalid_sent_rows > 0 {
            writeln!(
                text,
                "Skipped invalid rows: {} audit, {} Sentinel.",
                self.invalid_audit_rows, self.invalid_sent_rows
            )
            .expect("write to string");
        }
        text
    }
}
