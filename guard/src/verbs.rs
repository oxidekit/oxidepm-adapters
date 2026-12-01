use std::time::Duration;

use chrono::{DateTime, Utc};
use oxidepm_adapter_guard::holds::HoldRule;
use oxidepm_adapter_guard::ledger::{self, Report as LedgerReport};
use oxidepm_adapter_guard::publish::PublicStatus;
use oxidepm_adapter_proto::messages::{ActorView, InvokeParams, InvokeResult};
use oxidepm_adapter_sdk::Output;
use serde_json::{json, Value};
use tokio::time;

use crate::Guard;

const LEDGER_USAGE: &str = "Usage: oxidepm guard ledger [--lane NAME] [--json] | --grant";
const HOLD_USAGE: &str =
    "Usage: oxidepm guard hold add TAG --reason REASON --until RFC3339 | list | lift TAG";

/// Run one `guard` verb call and shape its reply.
pub(crate) async fn dispatch(guard: &Guard, call: InvokeParams, out: Output) -> InvokeResult {
    let args: Vec<_> = call.argv.iter().map(String::as_str).collect();
    let message = match (call.verb.as_str(), args.as_slice()) {
            ("guard", ["status"] | ["status", "--json"]) => {
                let mut status = json!(&*guard.status.borrow());
                status["active_holds"] = json!(guard.active_holds());
                let holds = guard.holds.borrow();
                status["app_holds"] = json!(holds.app_holds);
                status["hold_issues"] = json!(holds.hold_issues);
                status["hold_sync_error"] = json!(holds.hold_sync_error);
                status["public"] = json!(PublicStatus::new(
                    &guard.status.borrow(),
                    &guard.active_holds(),
                    guard.interval_seconds,
                    Utc::now()
                ));
                out.stdout(format!("{status}\n"));
                return InvokeResult {
                    exit_code: 0,
                    result: Some(status),
                };
            }
            ("guard", ["explain"]) => {
                let status = guard.status.borrow();
                let mut text = String::new();
                for metric in status.metrics.values() {
                    text.push_str(&metric.reason);
                    text.push('\n');
                }
                text.extend(guard.active_holds().iter().map(rule_line));
                let holds = guard.holds.borrow();
                for hold in holds.app_holds.values() {
                    text.push_str(&format!("app {} held for tag {} until {}: {}\n", hold.name, hold.tag, hold.expires_at.to_rfc3339(), hold.reason));
                }
                for issue in holds.hold_issues.values() {
                    text.push_str(&format!("app {}: {}\n", issue.name, issue.message));
                }
                if let Some(error) = &holds.hold_sync_error {
                    text.push_str(&format!("hold sync: {error}\n"));
                }
                out.stdout(text);
                return InvokeResult {
                    exit_code: 0,
                    result: None,
                };
            }
            ("guard", ["gate"] | ["gate", "--json"]) => {
                let status = guard.status.borrow();
                let result = json!({ "slots": status.slots });
                let text = if args.len() == 2 {
                    format!("{result}\n")
                } else if status.slots.is_empty() {
                    "No slot pools configured.\n".to_owned()
                } else {
                    status
                        .slots
                        .iter()
                        .map(|(pool, slots)| format!("{pool} {slots}\n"))
                        .collect()
                };
                out.stdout(text);
                return InvokeResult {
                    exit_code: 0,
                    result: Some(result),
                };
            }
            ("guard", ["hold", args @ ..]) => {
                match guard.hold_command(args, call.actor, call.dry_run).await {
                    Ok((text, result)) => {
                        out.stdout(text);
                        return InvokeResult { exit_code: 0, result: Some(result) };
                    }
                    Err(error) => error,
                }
            }
            ("guard", ["ledger", args @ ..]) => match guard.ledger_command(args) {
                Ok((text, result)) => {
                    out.stdout(text);
                    return InvokeResult {
                        exit_code: 0,
                        result: Some(result),
                    };
                }
                Err(error) => error,
            },
            ("guard", [command @ ("space" | "yield"), ..]) => {
                format!("guard {command} is not available yet")
            }
            _ => "Usage: oxidepm guard status [--json] | explain | gate [--json] | hold add|list|lift | ledger [--lane NAME] [--json] | ledger --grant".to_string(),
        };
    out.stderr(format!("{message}\n"));
    InvokeResult {
        exit_code: 2,
        result: Some(json!({ "error": message })),
    }
}

impl Guard {
    fn ledger_command(&self, args: &[&str]) -> Result<(String, Value), String> {
        match args {
            ["--grant"] => {
                let text = self
                    .ledger_roots
                    .iter()
                    .map(|root| format!("{root}\n"))
                    .collect::<String>();
                let text = if text.is_empty() {
                    "No lane roots are configured.\n".to_owned()
                } else {
                    text
                };
                Ok((text, json!({"fs_read": self.ledger_roots})))
            }
            [] | ["--json"] | ["--lane", _] | ["--lane", _, "--json"] | ["--json", "--lane", _] => {
                let mut report = self.ledger.borrow().clone();
                if let Some(index) = args.iter().position(|arg| *arg == "--lane") {
                    let lane = args[index + 1];
                    report.lanes.retain(|name, _| name == lane);
                    if report.lanes.is_empty() {
                        return Err(format!("no ledger lane named {lane}"));
                    }
                }
                let text = if args.contains(&"--json") {
                    format!("{}\n", json!(report))
                } else {
                    ledger_text(&report)
                };
                Ok((text, json!(report)))
            }
            _ => Err(LEDGER_USAGE.into()),
        }
    }

    fn active_holds(&self) -> Vec<HoldRule> {
        self.store
            .state
            .lock()
            .unwrap()
            .active_holds(Utc::now())
            .cloned()
            .collect()
    }

    async fn hold_command(
        &self,
        args: &[&str],
        actor: ActorView,
        dry_run: bool,
    ) -> Result<(String, Value), String> {
        if args == ["list"] {
            let holds = self.active_holds();
            let text = if holds.is_empty() {
                "No active hold rules.\n".into()
            } else {
                holds.iter().map(rule_line).collect()
            };
            return Ok((text, json!({"active_holds": holds})));
        }
        if actor.class != "human" {
            return Err("only a person may add or lift Guard hold rules".into());
        }
        let now = Utc::now();
        match args {
            ["add", tag, "--reason", reason, "--until", expires]
            | ["add", tag, "--until", expires, "--reason", reason] => {
                let expires_at = DateTime::parse_from_rfc3339(expires)
                    .map_err(|_| "hold expiry must be an RFC 3339 timestamp".to_string())?
                    .to_utc();
                let rule = HoldRule {
                    tag: (*tag).into(),
                    reason: (*reason).into(),
                    owner: actor,
                    expires_at,
                };
                rule.validate(now).map_err(|error| error.to_string())?;
                let rule = HoldRule {
                    reason: reason.trim().to_owned(),
                    ..rule
                };
                if !dry_run {
                    self.wait_for_writer().await?;
                    self.store
                        .state
                        .lock()
                        .unwrap()
                        .add_hold(&self.store.dir, rule.clone(), Utc::now())
                        .map_err(|error| error.to_string())?;
                    self.wake.notify_one();
                }
                let verb = if dry_run { "Would add" } else { "Added" };
                Ok((
                    format!("{verb} {}", rule_line(&rule)),
                    json!({"hold": rule, "dry_run": dry_run}),
                ))
            }
            ["lift", tag] => {
                let lifted = if dry_run {
                    self.active_holds()
                        .iter()
                        .filter(|rule| rule.tag == *tag)
                        .count()
                } else {
                    self.wait_for_writer().await?;
                    let lifted = self
                        .store
                        .state
                        .lock()
                        .unwrap()
                        .lift_holds(&self.store.dir, tag, Utc::now())
                        .map_err(|error| error.to_string())?;
                    self.wake.notify_one();
                    lifted
                };
                if lifted == 0 {
                    return Err("no active hold rule matches that tag".into());
                }
                let verb = if dry_run { "Would lift" } else { "Lifted" };
                Ok((
                    format!("{verb} {lifted} hold rule(s) for {tag}.\n"),
                    json!({"tag": tag, "lifted": lifted, "dry_run": dry_run}),
                ))
            }
            _ => Err(HOLD_USAGE.into()),
        }
    }

    async fn wait_for_writer(&self) -> Result<(), String> {
        let mut writer = self.writer.clone();
        time::timeout(Duration::from_secs(2), async {
            writer.wait_for(Option::is_some).await.map(drop)
        })
        .await
        .map_err(|_| "Guard is still starting. Try again shortly.")?
        .map_err(|_| "Guard could not open its state for writing".into())
    }
}

fn gib(bytes: u64) -> String {
    format!("{:.2} GiB", bytes as f64 / (1u64 << 30) as f64)
}

fn ledger_text(report: &LedgerReport) -> String {
    if report.lanes.is_empty() {
        return "No ledger lanes are configured.\n".into();
    }
    let mut text = String::new();
    for (name, lane) in &report.lanes {
        let scanning = if lane.scanning { " (scan running)" } else { "" };
        match &lane.figure {
            None => text.push_str(&format!("{name}: no completed scan yet{scanning}\n")),
            Some(figure) => {
                let accuracy = match figure.accuracy {
                    ledger::cache::Accuracy::Exact => "exact",
                    ledger::cache::Accuracy::UpperBound => "upper bound",
                };
                let split = match (figure.own_bytes, figure.shared_bytes) {
                    (Some(own), Some(shared)) => {
                        format!("own {}, shared {}", gib(own), gib(shared))
                    }
                    _ => format!("allocated {}", gib(figure.allocated_bytes)),
                };
                text.push_str(&format!(
                    "{name}: {split} ({accuracy}), {} files, scanned {}{scanning}\n",
                    figure.files,
                    figure.scanned_at.to_rfc3339()
                ));
                for note in &figure.notes {
                    text.push_str(&format!("  note: {note}\n"));
                }
            }
        }
    }
    text
}

fn rule_line(rule: &HoldRule) -> String {
    format!(
        "hold for tag {} until {} by {}:{}: {}\n",
        rule.tag,
        rule.expires_at.to_rfc3339(),
        rule.owner.class,
        rule.owner.label,
        rule.reason
    )
}
