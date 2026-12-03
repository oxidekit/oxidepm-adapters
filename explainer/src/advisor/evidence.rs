use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{EvidenceId, KnowledgeBase, Pattern, Suggestion};
use crate::model::{token_ok, MAX_TOKEN};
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
}

#[derive(Serialize)]
pub struct Advice<'a> {
    suggestions: Vec<Suggestion<'a>>,
    invalid_audit_rows: usize,
    omitted_suggestions: usize,
}

impl Evidence {
    pub fn at(now_ms: u64) -> Self {
        Self {
            now: now_ms,
            audit: BTreeMap::new(),
            invalid_audit_rows: 0,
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
        let Some(row) = row
            .filter(Value::is_object)
            .and_then(|row| serde_json::from_value::<AuditRow>(row).ok())
        else {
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
