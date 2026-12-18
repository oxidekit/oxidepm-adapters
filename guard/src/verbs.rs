use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs::File;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use oxidepm_adapter_guard::approvals::ApprovalError;
use oxidepm_adapter_guard::config::{valid_path, Config};
use oxidepm_adapter_guard::gate::override_mode::{
    ActiveOverride, OverrideRequest, PendingOverride, KIND, TTL_SECONDS,
};
use oxidepm_adapter_guard::gate::{
    Env, Gate, Request, RetryRelease, Until, Yield, Yields, DONE_GRACE_SECONDS,
};
use oxidepm_adapter_guard::holds::HoldRule;
use oxidepm_adapter_guard::ledger::forecast::Forecast;
use oxidepm_adapter_guard::ledger::lane_states::{parse_updates, LaneStates};
use oxidepm_adapter_guard::ledger::leftovers::{self, ReclaimRow};
use oxidepm_adapter_guard::ledger::{self, Report as LedgerReport};
use oxidepm_adapter_guard::publish::{reason_token, PublicGate, PublicWaiter};
use oxidepm_adapter_guard::space::{chunks, sudoers, usage, Reports, SYSFS_ROOT};
use oxidepm_adapter_guard::usage::{Percent, UsageStatus};
use oxidepm_adapter_proto::messages::{ActorView, InvokeParams, InvokeResult};
use oxidepm_adapter_proto::Limits;
use oxidepm_adapter_sdk::Output;
use oxidepm_core::approval::{sanitize_text, valid_id};
use oxidepm_core::validate::{check_app_name, check_tag};
use oxidepm_time::{Precision, Timestamp};
use serde_json::{json, Value};
use tokio::{task, time};

use crate::{explain, Guard};

const EXPLAIN_USAGE: &str = "Usage: oxidepm guard explain [--app NAME | --ticket ID | --tag TAG]";
const LEDGER_USAGE: &str = "Usage: oxidepm guard ledger [--lane NAME] [--json] | --grant | --leftovers [--json]\n       oxidepm guard ledger lane-state NAME=STATE [NAME=STATE...] | --list\n       oxidepm guard ledger protect-check PATH";
const FORECAST_USAGE: &str = "       oxidepm guard ledger --forecast [--json]";
const SPACE_USAGE: &str = "Usage: oxidepm guard space [--json] | space --discover | space --sudoers --user NAME | space --chunks [--json]";
const HOLD_USAGE: &str =
    "Usage: oxidepm guard hold add TAG --reason REASON --until RFC3339 | list | lift TAG";
const METER_USAGE: &str =
    "Usage: oxidepm guard usage set LABEL=PERCENT [LABEL=PERCENT ...] | show [--json]";
const GATE_USAGE: &str = "Usage: oxidepm guard gate acquire --project P --class C [--weight N] [--tag T]... [--lane L] [--label TEXT] [--log PATH] [--lease SECONDS] [--retry NAME] [--mutex KEY]\n       oxidepm guard gate release ID [--exit CODE [--conflict [--next-log PATH]]]\n       oxidepm guard gate renew ID --lease SECONDS\n       oxidepm guard gate cancel ID\n       oxidepm guard gate queue [--json]";
const YIELD_USAGE: &str = "Usage: oxidepm guard yield start PROJECT --slots N [--until done|RFC3339]\n       oxidepm guard yield off [PROJECT]\n       oxidepm guard yield list";
const OVERRIDE_USAGE: &str = "Usage: oxidepm guard override request --minutes N --reason TEXT\n       oxidepm guard override apply ID\n       oxidepm guard override list [--json]\n       oxidepm guard override cancel";
const OVERRIDE_ACTIVE: &str = "E_GUARD_OVERRIDE_ACTIVE: a freeze override is already active";

/// Run one `guard` verb call and shape its reply.
pub(crate) async fn dispatch(guard: &Guard, call: InvokeParams, out: Output) -> InvokeResult {
    let args: Vec<_> = call.argv.iter().map(String::as_str).collect();
    let message = match (call.verb.as_str(), args.as_slice()) {
            ("guard", ["help" | "--help"]) => {
                out.stdout(help_text());
                return InvokeResult { exit_code: 0, result: None };
            }
            ("guard", ["status"] | ["status", "--json"]) => {
                let public = match guard.gate.public().await {
                    Ok(public) => public,
                    Err(error) => return refuse(out, error),
                };
                let mut status = json!(&guard.status.borrow().status);
                status["active_holds"] = json!(guard.active_holds());
                let holds = guard.holds.borrow();
                status["app_holds"] = json!(holds.app_holds);
                status["hold_issues"] = json!(holds.hold_issues);
                status["hold_sync_error"] = json!(holds.hold_sync_error);
                status["usage"] = json!(public.usage);
                status["public"] = json!(public);
                out.stdout(format!("{status}\n"));
                return InvokeResult {
                    exit_code: 0,
                    result: Some(status),
                };
            }
            ("guard", ["explain"]) => {
                let status = guard.status.borrow();
                let mut text = String::new();
                for metric in status.status.metrics.values() {
                    text.push_str(&metric.reason);
                    text.push('\n');
                }
                text.push_str(&forecast_text(status.status.forecast.values()));
                text.extend(guard.active_holds().iter().map(rule_line));
                let holds = guard.holds.borrow();
                for hold in holds.app_holds.values() {
                    text.push_str(&format!("app {} held for tag {} until {}: {}\n", hold.name, hold.tag, hold.expires_at.rfc3339_plus00(), hold.reason));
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
            ("guard", ["gate", ..] | ["explain", "--ticket", _]) if call.actor.class != "human" => {
                "only a person may use Guard build tickets".into()
            }
            ("guard", ["explain", args @ ..]) => {
                let answer = match args {
                    ["--help" | "help"] => Ok(format!("{EXPLAIN_USAGE}\n")),
                    ["--app", name] => guard.explain_app(name).await,
                    ["--ticket", id] => guard.gate.explain_ticket(id.to_string()).await,
                    ["--tag", tag] => explain::tag(&guard.active_holds(), tag),
                    _ => Err(format!("E_GUARD_EXPLAIN_USAGE: invalid selector\n{EXPLAIN_USAGE}")),
                };
                return match answer {
                    Ok(text) => {
                        out.stdout(text);
                        InvokeResult { exit_code: 0, result: None }
                    }
                    Err(error) => refuse(out, error),
                };
            }
            ("guard", ["gate"] | ["gate", "--json"]) => {
                let public = match guard.gate.public().await {
                    Ok(public) => public,
                    Err(error) => return refuse(out, error),
                };
                let status = guard.status.borrow();
                let slots = &status.status.slots;
                // The CLI prints the result only in JSON mode.
                let result = json!({ "slots": slots, "queue": public.gate.queue });
                let text = if args.len() == 2 {
                    format!("{result}\n")
                } else if slots.is_empty() {
                    "No slot pools configured.\n".to_owned()
                } else {
                    slots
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
            ("guard", ["gate", "help" | "--help"]) => {
                out.stdout(format!("{GATE_USAGE}\nQueued calls return 10. Read gate.status.txt to wait for a turn.\n"));
                return InvokeResult { exit_code: 0, result: None };
            }
            ("guard", ["gate", "acquire" | "release" | "renew" | "cancel" | "queue", ..]) => {
                return match guard.gate_command(&args[1..], call.dry_run).await {
                    Ok(reply) => {
                        out.stdout(reply.text);
                        InvokeResult { exit_code: reply.code, result: Some(reply.result) }
                    }
                    Err(error) => refuse(out, error),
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
            ("guard", ["ledger", "clean", args @ ..]) => {
                return guard.dispatch_cleanup(args, &call.actor, call.dry_run, out).await;
            }
            ("guard", ["ledger", args @ ..]) => match guard.ledger_command(args, &call.actor, call.dry_run).await {
                Ok((text, result)) => {
                    out.stdout(text);
                    return InvokeResult {
                        exit_code: 0,
                        result: Some(result),
                    };
                }
                Err(error) => error,
            },
            ("guard", ["yield", ..]) if call.actor.class != "human" => {
                "only a person may use Guard yield mode".into()
            }
            ("guard", ["yield", "help" | "--help"]) => {
                out.stdout(format!("{YIELD_USAGE}\n"));
                return InvokeResult { exit_code: 0, result: None };
            }
            ("guard", ["yield", args @ ..]) => {
                return match guard.yield_command(args, call.actor, call.dry_run).await {
                    Ok(reply) => {
                        out.stdout(reply.text);
                        InvokeResult { exit_code: reply.code, result: Some(reply.result) }
                    }
                    Err(error) => refuse(out, error),
                };
            }
            ("guard", ["usage", args @ ..]) => match guard.usage_command(args, &call.actor, call.dry_run).await {
                Ok((text, result)) => {
                    out.stdout(text);
                    return InvokeResult { exit_code: 0, result: Some(result) };
                }
                Err(error) => error,
            },
            ("guard", ["override", "request" | "apply" | "cancel", ..]) if call.actor.class != "human" => {
                "only a person may request, apply, or cancel a freeze override".into()
            }
            ("guard", ["override", args @ ..]) => match guard.override_command(args, call.dry_run).await {
                Ok((text, result)) => {
                    out.stdout(text);
                    return InvokeResult { exit_code: 0, result: Some(result) };
                }
                Err(error) => error,
            },
            ("guard", ["space", "--chunks"]) => return guard.chunk_reports(out).await,
            ("guard", ["space", args @ ..]) => match guard.space_command(args).await {
                Ok((text, result)) => {
                    out.stdout(text);
                    return InvokeResult { exit_code: 0, result: Some(result) };
                }
                Err(error) => error,
            },
            _ => "Usage: oxidepm guard status [--json] | explain | gate [--json] | hold add|list|lift | ledger [--lane NAME] [--json] | ledger --grant | space [--json|--discover] | yield start|off|list | usage set|show | override request|apply|list|cancel".to_string(),
        };
    refuse(out, message)
}

fn help_text() -> String {
    [
        "Usage: oxidepm guard help",
        "oxidepm guard status [--json]",
        EXPLAIN_USAGE,
        "oxidepm guard gate [--json]",
        GATE_USAGE,
        HOLD_USAGE,
        LEDGER_USAGE,
        FORECAST_USAGE,
        crate::cleanup::USAGE,
        SPACE_USAGE,
        YIELD_USAGE,
        METER_USAGE,
        OVERRIDE_USAGE,
        "",
        "Use --dry-run before guard to preview changes.",
        "Exit codes are 0 for success, 10 for a queued acquire, and 2 for usage errors or refusals.",
        "",
    ]
    .join("\n")
}

pub(crate) fn refuse(out: Output, message: String) -> InvokeResult {
    out.stderr(format!("{message}\n"));
    InvokeResult {
        exit_code: 2,
        result: Some(json!({ "error": message })),
    }
}

impl Guard {
    async fn space_command(&self, args: &[&str]) -> Result<(String, Value), String> {
        let sysfs = Path::new(SYSFS_ROOT);
        match args {
            ["--sudoers", "--user", user] => {
                let state = self.store.dir.clone();
                let user = (*user).to_owned();
                let candidate = task::spawn_blocking(move || {
                    let config = Config::load(&state).map_err(|error| error.to_string())?;
                    sudoers::generate(&config, &user)
                })
                .await
                .map_err(|error| format!("could not generate the sudo rule: {error}"))??;
                let result = json!(candidate);
                if candidate.sudoers.len() > Limits::PROTOCOL_1.invoke_output_frame
                    || result.to_string().len() > Limits::PROTOCOL_1.max_line - 1024
                {
                    return Err("the sudo rule is too large to print in one reply".into());
                }
                Ok((candidate.sudoers, result))
            }
            ["--discover"] => {
                let filesystems = task::spawn_blocking(move || usage::discover(sysfs))
                    .await
                    .map_err(|error| format!("could not discover btrfs filesystems: {error}"))?
                    .map_err(|error| format!("could not discover btrfs filesystems: {error}"))?;
                let text = if filesystems.is_empty() {
                    "No btrfs filesystems found.\n".into()
                } else {
                    filesystems
                        .iter()
                        .map(|item| {
                            format!(
                                "{}  label {:?}  devices {}\n",
                                item.uuid,
                                item.label,
                                item.devices.join(", ")
                            )
                        })
                        .collect()
                };
                Ok((text, json!({ "filesystems": filesystems })))
            }
            [] | ["--json"] => {
                let sampler = self.space.clone();
                let space = task::spawn_blocking(move || sampler.read(sysfs))
                    .await
                    .map_err(|error| format!("could not read btrfs space: {error}"))?;
                let result = json!({ "space": space });
                let text = if args == ["--json"] {
                    format!("{result}\n")
                } else {
                    space_text(&space)
                };
                Ok((text, result))
            }
            _ => Err(SPACE_USAGE.into()),
        }
    }

    async fn chunk_reports(&self, out: Output) -> InvokeResult {
        let state = self.store.dir.clone();
        let progress = out.clone();
        let result = task::spawn_blocking(move || {
            let mut reports = serde_json::Map::new();
            let mut remaining = Limits::PROTOCOL_1.max_line - 1024;
            let mut omitted = 0;
            chunks::read(&state, Timestamp::now(), |name, report| {
                let heading = format!("Helper output: {name}\n");
                if heading.len() + report.len() <= Limits::PROTOCOL_1.invoke_output_frame {
                    progress.stdout(format!("{heading}{report}"));
                } else {
                    progress.stdout(heading);
                    progress.stdout(report.clone());
                }

                let report = json!(report);
                let size = name.len() + report.to_string().len() + 4;
                if size <= remaining {
                    remaining -= size;
                    reports.insert(name, report);
                } else {
                    omitted += 1;
                }
            });
            if reports.is_empty() {
                progress.stdout(chunks::UNAVAILABLE);
                json!({ "chunks": reports, "message": chunks::UNAVAILABLE.trim_end() })
            } else if omitted > 0 {
                json!({ "chunks": reports, "omitted": omitted })
            } else {
                json!({ "chunks": reports })
            }
        })
        .await;
        match result {
            Ok(result) => InvokeResult {
                exit_code: 0,
                result: Some(result),
            },
            Err(error) => refuse(
                out,
                format!("could not display btrfs helper output: {error}"),
            ),
        }
    }

    async fn yield_command(
        &self,
        args: &[&str],
        actor: ActorView,
        dry_run: bool,
    ) -> Result<GateReply, String> {
        let command = YieldCommand::parse(args, actor)?;
        let permit = if dry_run {
            None
        } else {
            Some(self.wait_for_writer().await?)
        };
        self.gate.invoke_yield(command, permit).await
    }

    async fn override_command(
        &self,
        args: &[&str],
        dry_run: bool,
    ) -> Result<(String, Value), String> {
        match args {
            ["help" | "--help"] => Ok((format!("{OVERRIDE_USAGE}\n"), Value::Null)),
            ["list"] | ["list", "--json"] => {
                let active = self
                    .gate
                    .edit_overrides(None, |state, now| Ok(state.active(now).cloned()))
                    .await?;
                let mut result = json!({"active":active});
                let mut text = "No active freeze override.\n".to_owned();
                if let Some(active) = active {
                    let expires = active.expires_at();
                    result["active"]["expires_at"] = json!(expires);
                    text = format!(
                        "approval={} expires_at={}\n",
                        active.approval_id,
                        expires.rfc3339(Precision::Auto)
                    );
                }
                if args.contains(&"--json") {
                    text = format!("{result}\n");
                }
                Ok((text, result))
            }
            ["request", "--minutes", minutes, "--reason", reason]
            | ["request", "--reason", reason, "--minutes", minutes] => {
                let minutes = minutes
                    .parse()
                    .map_err(|_| "Override minutes must be between 1 and 60.")?;
                let request = OverrideRequest::new(minutes, Timestamp::now())?;
                if sanitize_text(reason).trim().is_empty() {
                    return Err("A freeze override needs a reason.".into());
                }
                if dry_run {
                    return Ok((
                        format!("Would request approval for a {minutes}-minute freeze override.\n"),
                        json!({"dry_run":true}),
                    ));
                }
                let permit = self.wait_for_writer().await?;
                let _ordered = self.override_commands.lock().await;
                let approval = self
                    .approval
                    .request(&request.binding(), reason, TTL_SECONDS)
                    .await
                    .map_err(|error| error.to_string())?;
                let id = approval.id.clone();
                let saved = self
                    .gate
                    .edit_overrides(Some(permit), move |state, now| {
                        state.remember(
                            approval.id,
                            PendingOverride {
                                request,
                                expires_at: Timestamp::try_from(approval.expires_at)
                                    .unwrap_or(Timestamp::MAX),
                                decision_seen: false,
                            },
                            now,
                        );
                        Ok(())
                    })
                    .await;
                if let Err(error) = saved {
                    let _ = self.approval.cancel(&id).await;
                    return Err(error);
                }
                Ok((
                    format!("approval={id}\noxidepm approvals approve {id}\n"),
                    json!({"approval":id}),
                ))
            }
            ["apply", id] if valid_id(id) => {
                if dry_run {
                    return Ok((
                        format!("Would apply freeze override approval {id}.\n"),
                        json!({"dry_run":true,"approval":id}),
                    ));
                }
                let active = self.apply_override(id).await?;
                let expires = active.expires_at();
                Ok((
                    format!(
                        "Applied freeze override {id} until {}.\n",
                        expires.rfc3339(Precision::Auto)
                    ),
                    json!({"approval":id,"expires_at":expires}),
                ))
            }
            ["apply", _] => Err(ApprovalError::NotFound.to_string()),
            ["cancel"] => {
                if dry_run {
                    return Ok((
                        "Would cancel the active freeze override.\n".into(),
                        json!({"dry_run":true}),
                    ));
                }
                let permit = self.wait_for_writer().await?;
                let _ordered = self.override_commands.lock().await;
                let cancelled = self
                    .gate
                    .edit_overrides(Some(permit), |state, now| {
                        let was_active = state.active(now).is_some();
                        state.clear();
                        Ok(was_active)
                    })
                    .await?;
                let text = if cancelled {
                    "Cancelled the freeze override.\n"
                } else {
                    "No active freeze override.\n"
                };
                Ok((text.into(), json!({"cancelled":cancelled})))
            }
            _ => Err(OVERRIDE_USAGE.into()),
        }
    }

    async fn apply_override(&self, id: &str) -> Result<ActiveOverride, String> {
        let permit = self.wait_for_writer().await?;
        let _ordered = self.override_commands.lock().await;
        let approval = self
            .approval
            .show(id)
            .await
            .map_err(|error| error.to_string())?;
        if approval.kind != KIND {
            return Err(ApprovalError::NotFound.to_string());
        }
        let approved = ApprovalError::require_approved(approval.state);
        match approved {
            Ok(()) | Err(ApprovalError::Denied) => {}
            Err(error) => return Err(error.to_string()),
        }

        let key = id.to_owned();
        let pending = self
            .gate
            .edit_overrides(None, move |state, now| {
                if approved.is_ok() && state.active(now).is_some() {
                    return Err(OVERRIDE_ACTIVE.into());
                }
                state
                    .pending(&key)
                    .cloned()
                    .ok_or_else(|| ApprovalError::NotFound.to_string())
            })
            .await?;
        let binding = pending.request.binding();
        if !binding.matches(&approval) {
            return Err(ApprovalError::Conflict.to_string());
        }
        if !pending.decision_seen {
            self.approval
                .note_decision(&approval)
                .await
                .map_err(|error| error.to_string())?;
            let key = id.to_owned();
            self.gate
                .edit_overrides(Some(permit.clone()), move |state, _| {
                    state.mark_decision_seen(&key);
                    Ok(())
                })
                .await?;
        }
        approved.map_err(|error| error.to_string())?;

        let consumed = self
            .approval
            .consume(id, &binding)
            .await
            .map_err(|error| error.to_string())?;
        let key = id.to_owned();
        let active = self
            .gate
            .edit_overrides(Some(permit), move |state, now| {
                if state.active(now).is_some() {
                    return Err(OVERRIDE_ACTIVE.into());
                }
                Ok(state.activate(key, &pending.request, now))
            })
            .await?;
        if let Err(error) = self.approval.note_use(&consumed).await {
            eprintln!("guard: freeze override {id}: {error}");
        }
        Ok(active)
    }

    async fn gate_command(&self, args: &[&str], dry_run: bool) -> Result<GateReply, String> {
        let command = GateCommand::parse(args)?;
        let permit = if dry_run {
            None
        } else {
            let permit = self
                .wait_for_writer()
                .await
                .map_err(|error| format!("E_GUARD_GATE_UNAVAILABLE: {error}"))?;
            let mut status = self.status.clone();
            time::timeout(Duration::from_secs(2), async {
                status
                    .wait_for(|machine| machine.sampled_at.is_some())
                    .await
                    .map(drop)
            })
            .await
            .ok()
            .and_then(Result::ok)
            .ok_or_else(|| {
                "E_GUARD_GATE_UNAVAILABLE: Guard has not sampled the machine".to_owned()
            })?;
            Some(permit)
        };
        self.gate.invoke(command, permit).await
    }

    async fn ledger_command(
        &self,
        args: &[&str],
        actor: &ActorView,
        dry_run: bool,
    ) -> Result<(String, Value), String> {
        match args {
            ["--help" | "help"] => Ok((
                format!(
                    "{LEDGER_USAGE}\n{FORECAST_USAGE}\n       oxidepm guard ledger clean --help\n"
                ),
                Value::Null,
            )),
            ["--forecast"] | ["--forecast", "--json"] | ["--json", "--forecast"] => {
                let status = self.status.borrow();
                let forecasts = &status.status.forecast;
                let result = json!({"forecast": forecasts});
                let text = if args.contains(&"--json") {
                    format!("{result}\n")
                } else if forecasts.is_empty() {
                    "No mount forecasts available.\n".to_owned()
                } else {
                    forecast_text(forecasts.values())
                };
                Ok((text, result))
            }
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
            ["--leftovers"] | ["--leftovers", "--json"] | ["--json", "--leftovers"] => {
                let states = LaneStates::load(&self.store.dir).map_err(lane_state_error)?;
                let report = self.ledger.borrow();
                let rows = leftovers::rows(
                    &report,
                    &states,
                    self.reclaim_min_age_days,
                    Timestamp::now(),
                );
                let result = json!({"rows": rows});
                let text = if args.contains(&"--json") {
                    format!("{result}\n")
                } else {
                    reclaim_text(&rows)
                };
                Ok((text, result))
            }
            ["lane-state", args @ ..] if actor.class == "human" => {
                self.lane_state_command(args, dry_run).await
            }
            ["lane-state", ..] => Err("only a person may use Guard lane state commands".into()),
            ["protect-check", path] => {
                let path = Path::new(path);
                if !valid_path(path) {
                    return Err("protect-check requires an absolute path without '..' or control characters".into());
                }
                let protection = self.protection.check(path);
                let reason =
                    protection.map_or("no configured protection matched", |hit| hit.reason());
                let protected = protection.is_some();
                let answer = if protected { "yes" } else { "no" };
                Ok((
                    format!("protected {answer}: {reason}\n"),
                    json!({
                        "path": path, "protected": protected, "reason": reason
                    }),
                ))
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

    async fn lane_state_command(
        &self,
        args: &[&str],
        dry_run: bool,
    ) -> Result<(String, Value), String> {
        if args == ["--list"] {
            let states = LaneStates::load(&self.store.dir).map_err(lane_state_error)?;
            let text = if states.lanes.is_empty() {
                "No lane states are recorded.\n".into()
            } else {
                states
                    .lanes
                    .iter()
                    .map(|(name, record)| {
                        format!(
                            "{name} {} {}\n",
                            record.state.as_str(),
                            record.updated_at.rfc3339_plus00()
                        )
                    })
                    .collect()
            };
            return Ok((text, json!(states)));
        }
        if args.is_empty() {
            return Err(LEDGER_USAGE.into());
        }
        let updates = parse_updates(args, Timestamp::now())?;
        if !dry_run {
            let _permit = self.wait_for_writer().await?;
            let mut states = LaneStates::load(&self.store.dir).map_err(lane_state_error)?;
            states.lanes.extend(updates.clone());
            states.save(&self.store.dir).map_err(lane_state_error)?;
        }
        let action = if dry_run { "Would set" } else { "Set" };
        let text = updates
            .iter()
            .map(|(name, record)| format!("{action} {name} to {}\n", record.state.as_str()))
            .collect();
        Ok((text, json!({"lanes": updates, "dry_run": dry_run})))
    }

    fn active_holds(&self) -> Vec<HoldRule> {
        self.store.active_holds(Timestamp::now())
    }

    async fn usage_command(
        &self,
        args: &[&str],
        actor: &ActorView,
        dry_run: bool,
    ) -> Result<(String, Value), String> {
        match args {
            ["show"] | ["show", "--json"] => {
                let usage = self.store.usage_status(Timestamp::now());
                let result = json!({ "usage": usage });
                let text = if args == ["show", "--json"] {
                    format!("{result}\n")
                } else {
                    usage_text(&usage)
                };
                Ok((text, result))
            }
            ["set", ..] if actor.class != "human" => {
                Err("only a person may submit Guard usage readings".into())
            }
            ["set", first, rest @ ..] => {
                let mut readings = BTreeMap::new();
                for arg in std::iter::once(first).chain(rest) {
                    let (label, percent) = arg.split_once('=').ok_or(METER_USAGE)?;
                    check_app_name(label)
                        .map_err(|error| format!("invalid usage label: {error}"))?;
                    let percent: Percent = percent
                        .parse()
                        .map_err(|error| format!("{label}: {error}"))?;
                    if readings.insert(label.to_owned(), percent).is_some() {
                        return Err(format!("repeated usage meter {label:?}"));
                    }
                }
                let mut text = if dry_run {
                    "Would record usage readings:\n".to_owned()
                } else {
                    "Recorded usage readings:\n".to_owned()
                };
                for (label, percent) in &readings {
                    let _ = writeln!(text, "{label} {percent}%");
                }
                let permit = if dry_run {
                    None
                } else {
                    Some(self.wait_for_writer().await?)
                };
                let store = self.store.clone();
                let change = task::spawn_blocking(move || {
                    let _permit = permit;
                    store.set_usage(readings, dry_run)
                })
                .await
                .map_err(|error| format!("usage command stopped: {error}"))??;
                if !dry_run {
                    self.wake.notify_one();
                    self.gate.wake.notify_one();
                }
                for event in &change.events {
                    let _ = writeln!(text, "{} {}", event.label, event.level);
                }
                if dry_run {
                    for rule in &change.holds {
                        match change
                            .previous_holds
                            .iter()
                            .find(|old| old.owner == rule.owner && old.tag == rule.tag)
                        {
                            Some(old) if old == rule => {}
                            Some(_) => {
                                let _ = write!(text, "Would renew {}", rule_line(rule));
                            }
                            None => {
                                let _ = write!(text, "Would add {}", rule_line(rule));
                            }
                        }
                    }
                    for rule in &change.lifted {
                        let _ = write!(text, "Would lift {}", rule_line(rule));
                    }
                }
                Ok((
                    text,
                    json!({
                        "usage": change.status,
                        "new_events": change.events,
                        "automatic_holds": change.holds,
                        "lifted_holds": change.lifted,
                        "dry_run": dry_run,
                    }),
                ))
            }
            _ => Err(METER_USAGE.into()),
        }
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
        let now = Timestamp::now();
        match args {
            ["add", tag, "--reason", reason, "--until", expires]
            | ["add", tag, "--until", expires, "--reason", reason] => {
                let expires_at = parse_hold_expiry(expires)?;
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
                        .add_hold(&self.store.dir, rule.clone(), Timestamp::now())
                        .map_err(|error| error.to_string())?;
                    self.wake.notify_one();
                    self.gate.wake.notify_one();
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
                        .lift_holds(&self.store.dir, tag, Timestamp::now())
                        .map_err(|error| error.to_string())?;
                    self.wake.notify_one();
                    self.gate.wake.notify_one();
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

    pub(crate) async fn wait_for_writer(&self) -> Result<Arc<File>, String> {
        let mut writer = self.writer.clone();
        time::timeout(Duration::from_secs(2), async {
            writer
                .wait_for(Option::is_some)
                .await
                .map(|lock| lock.clone().expect("writer lock"))
        })
        .await
        .map_err(|_| "Guard is still starting. Try again shortly.")?
        .map_err(|_| "Guard could not open its state for writing".into())
    }
}

fn usage_text(usage: &UsageStatus) -> String {
    if usage.meters.is_empty() {
        return "No usage meters configured.\n".into();
    }
    let mut text = String::new();
    for (label, reading) in &usage.meters {
        match (reading.percent, reading.age_seconds) {
            (Some(percent), Some(age)) => {
                let _ = writeln!(text, "{label} {percent}% ({age}s old, {})", reading.level);
            }
            _ => {
                let _ = writeln!(text, "{label} no reading ({})", reading.level);
            }
        }
    }
    text
}

pub(crate) enum YieldCommand {
    Start {
        project: String,
        slots: u32,
        until: Option<Until>,
        owner: ActorView,
    },
    Off(Option<String>),
    List,
}

impl YieldCommand {
    fn parse(args: &[&str], owner: ActorView) -> Result<Self, String> {
        let (project, slots, until) = match args {
            ["start", project, "--slots", slots] => (*project, *slots, None),
            ["start", project, "--slots", slots, "--until", until]
            | ["start", project, "--until", until, "--slots", slots] => {
                let until = match *until {
                    "done" => Until::Done {
                        grace_seconds: DONE_GRACE_SECONDS,
                    },
                    value => Until::At(
                        Timestamp::parse_rfc3339(value)
                            .map_err(|_| "--until requires done or an RFC3339 timestamp")?,
                    ),
                };
                (*project, *slots, Some(until))
            }
            ["off", project] => {
                check_tag(project).map_err(|error| format!("invalid yield project: {error}"))?;
                return Ok(Self::Off(Some((*project).into())));
            }
            ["off"] => return Ok(Self::Off(None)),
            ["list"] | ["list", "--json"] => return Ok(Self::List),
            _ => return Err(YIELD_USAGE.into()),
        };
        Ok(Self::Start {
            project: project.into(),
            slots: slots
                .parse()
                .map_err(|_| "--slots requires a nonnegative integer")?,
            until,
            owner,
        })
    }

    pub fn apply(
        self,
        yields: &mut Yields,
        now: Timestamp,
        dry_run: bool,
    ) -> Result<GateReply, String> {
        let (text, mut result) = match self {
            Self::Start {
                project,
                slots,
                until,
                owner,
            } => {
                let rule = Yield::new(project, slots, until, now, owner)?;
                let text = format!("Started {}", yield_line(&rule));
                let result = json!({"yield": rule});
                yields.start(rule);
                (text, result)
            }
            Self::Off(project) => {
                let removed = yields.off(project.as_deref());
                let text = match &project {
                    Some(project) => format!("Ended {removed} yield rule(s) for {project}.\n"),
                    None => format!("Ended {removed} yield rule(s).\n"),
                };
                (text, json!({"removed": removed, "project": project}))
            }
            Self::List => {
                let current = yields.active();
                let text = if current.is_empty() {
                    "No active yields.\n".to_owned()
                } else {
                    current.iter().map(yield_line).collect()
                };
                (text, json!({"yields": current}))
            }
        };
        let text = if dry_run {
            result["dry_run"] = json!(true);
            format!("Would apply: {text}")
        } else {
            text
        };
        Ok(GateReply {
            code: 0,
            text,
            result,
        })
    }
}

fn yield_line(rule: &Yield) -> String {
    let until = match rule.until {
        Until::Done { grace_seconds } => format!("done ({grace_seconds} seconds idle)"),
        Until::At(until) => until.rfc3339(Precision::Auto),
    };
    format!(
        "yield for {} with {} slot(s) per other project until {}\n",
        rule.project, rule.slots, until
    )
}

pub(crate) enum GateCommand {
    Acquire(Request),
    Release(String, Option<i32>),
    ReleaseConflict {
        id: String,
        code: i32,
        next_log: Option<String>,
    },
    Renew(String, i64),
    Cancel(String),
    Queue,
}

pub(crate) struct GateReply {
    code: i32,
    text: String,
    result: Value,
}

impl GateCommand {
    fn parse(args: &[&str]) -> Result<Self, String> {
        let command = match args {
            ["acquire", options @ ..] => Self::Acquire(acquire_options(options)?),
            ["release", id] => Self::Release((*id).into(), None),
            ["release", id, "--exit", code] => {
                Self::Release((*id).into(), Some(number(code, "--exit")?))
            }
            ["release", id, "--exit", code, "--conflict", options @ ..] => {
                let next_log = match options {
                    [] => None,
                    ["--next-log", path] => Some((*path).into()),
                    _ => return Err(GATE_USAGE.into()),
                };
                Self::ReleaseConflict {
                    id: (*id).into(),
                    code: number(code, "--exit")?,
                    next_log,
                }
            }
            ["renew", id, "--lease", seconds] => {
                Self::Renew((*id).into(), number(seconds, "--lease")?)
            }
            ["cancel", id] => Self::Cancel((*id).into()),
            ["queue"] | ["queue", "--json"] => Self::Queue,
            _ => return Err(GATE_USAGE.into()),
        };
        Ok(command)
    }

    pub fn apply(
        self,
        gate: &mut Gate,
        now: Timestamp,
        env: &Env<'_>,
        dry_run: bool,
    ) -> Result<GateReply, String> {
        let (code, line, mut result) = match self {
            Self::Acquire(request) => {
                if gate.history_full() {
                    return Err("E_GUARD_GATE_UNAVAILABLE: job history has not been saved".into());
                }
                let id = gate
                    .submit(request, now, env)
                    .map_err(|error| error.to_string())?
                    .id;
                gate.tick(now, env);
                let snapshot = gate.snapshot();
                match snapshot.running.iter().find(|ticket| ticket.id == id) {
                    Some(ticket) => {
                        let expires = ticket
                            .lease_expires_at
                            .expect("running ticket has a deadline");
                        let expires = expires.rfc3339(Precision::Auto);
                        (
                            0,
                            format!("ticket={id} state=granted lease_expires={expires}\n"),
                            json!({"ticket": id, "state": "granted", "lease_expires": expires}),
                        )
                    }
                    None => {
                        let PublicWaiter {
                            position, reason, ..
                        } = PublicGate::new(snapshot, now)
                            .queue
                            .into_iter()
                            .find(|entry| entry.ticket == id)
                            .expect("new ticket is active");
                        let reason = reason_token(&reason);
                        (
                            10,
                            format!(
                                "ticket={id} state=queued position={position} reason={reason}\n"
                            ),
                            json!({"ticket": id, "state": "queued", "position": position, "reason": reason}),
                        )
                    }
                }
            }
            Self::Release(id, code) => {
                // A caller can also give up its request while it is waiting.
                let queued = gate
                    .snapshot()
                    .queued
                    .iter()
                    .any(|entry| entry.ticket.id == id);
                if queued {
                    gate.cancel(&id, now)
                } else {
                    gate.release(&id, code, now)
                }
                .map_err(|error| error.to_string())?;
                (0, format!("Released {id}.\n"), json!({"ticket": id}))
            }
            Self::ReleaseConflict { id, code, next_log } => {
                match gate
                    .release_conflict(&id, code, next_log, now)
                    .map_err(|error| error.to_string())?
                {
                    RetryRelease::Queued { id } => (
                        0,
                        format!("ticket={id} state=queued reason=retry_backoff\n"),
                        json!({"ticket": id, "state": "queued", "reason": "retry_backoff"}),
                    ),
                    RetryRelease::Capped => (
                        0,
                        format!("ticket={id} state=done outcome=retry_cap\n"),
                        json!({"ticket": id, "state": "done", "outcome": "retry_cap"}),
                    ),
                }
            }
            Self::Renew(id, seconds) => {
                let expires = gate
                    .renew(&id, seconds, now)
                    .map_err(|error| error.to_string())?;
                let expires = expires.rfc3339(Precision::Auto);
                (
                    0,
                    format!("ticket={id} lease_expires={expires}\n"),
                    json!({"ticket": id, "lease_expires": expires}),
                )
            }
            Self::Cancel(id) => {
                gate.cancel(&id, now).map_err(|error| error.to_string())?;
                (0, format!("Cancelled {id}.\n"), json!({"ticket": id}))
            }
            Self::Queue => {
                let public = PublicGate::new(gate.snapshot(), now);
                return Ok(GateReply {
                    code: 0,
                    text: public.ticket_lines(),
                    result: json!(public),
                });
            }
        };
        if dry_run {
            result["dry_run"] = json!(true);
        }
        let text = if dry_run {
            format!("Would apply: {line}")
        } else {
            line
        };
        Ok(GateReply {
            code: if dry_run { 0 } else { code },
            text,
            result,
        })
    }
}

fn acquire_options(args: &[&str]) -> Result<Request, String> {
    let args = args.strip_prefix(&["--"]).unwrap_or(args);
    let (mut project, mut class, mut weight, mut lane, mut label, mut log_path, mut lease_seconds) =
        (None, None, None, None, None, None, None);
    let mut tags = Vec::new();
    let mut retry = None;
    let mut mutex = None;
    for pair in args.chunks(2) {
        match pair {
            ["--project", value] if project.is_none() => project = Some((*value).into()),
            ["--class", value] if class.is_none() => class = Some((*value).into()),
            ["--weight", value] if weight.is_none() => weight = Some(number(value, "--weight")?),
            ["--tag", value] => tags.push((*value).into()),
            ["--lane", value] if lane.is_none() => lane = Some((*value).into()),
            ["--label", value] if label.is_none() => label = Some((*value).into()),
            ["--log", value] if log_path.is_none() => log_path = Some((*value).into()),
            ["--lease", value] if lease_seconds.is_none() => {
                lease_seconds = Some(number(value, "--lease")?);
            }
            ["--retry", value] if retry.is_none() => retry = Some((*value).into()),
            ["--mutex", value] if mutex.is_none() => mutex = Some((*value).into()),
            _ => return Err(GATE_USAGE.into()),
        }
    }
    Ok(Request {
        project: project.ok_or(GATE_USAGE)?,
        class: class.ok_or(GATE_USAGE)?,
        weight: weight.unwrap_or(1),
        tags,
        lane,
        label: label.unwrap_or_default(),
        log_path,
        lease_seconds,
        retry,
        mutex,
    })
}

fn number<T: std::str::FromStr>(value: &str, option: &str) -> Result<T, String> {
    value
        .parse()
        .map_err(|_| format!("{option} requires an integer"))
}

fn gib(bytes: u64) -> String {
    format!("{:.2} GiB", bytes as f64 / (1u64 << 30) as f64)
}

fn space_text(reports: &Reports) -> String {
    if reports.is_empty() {
        return "No btrfs space checks configured.\n".into();
    }
    let mut text = String::new();
    for (name, report) in reports {
        let _ = writeln!(
            text,
            "{name} ({}, UUID {})",
            report.mount.display(),
            report.uuid
        );
        let Some(usage) = &report.usage else {
            let prefix = if report.unsupported {
                "unsupported: "
            } else {
                ""
            };
            let _ = writeln!(
                text,
                "  {prefix}{}",
                report.reason.as_deref().unwrap_or("unavailable")
            );
            continue;
        };
        if usage.uuid_unverified {
            let _ = writeln!(
                text,
                "  UUID unverified. Check that this UUID belongs to the mount."
            );
        }
        let _ = writeln!(
            text,
            "  Label {:?}, devices {}\n  df free {} B, device size {} B, allocated {} B, unallocated {} B",
            usage.label, usage.devices.join(", "), usage.df_free_bytes, usage.device_total_bytes,
            usage.allocated_bytes, usage.unallocated_bytes,
        );
        let _ = writeln!(
            text,
            "  Data ({}) {} / {} B used, metadata ({}) {} / {} B used ({:.2}%, {} B free)\n  System ({}) {} / {} B used, global reserve {} B, allocation ratio {:.4}",
            usage.data_profiles.join(", "), usage.data_used_bytes, usage.data_total_bytes,
            usage.metadata_profiles.join(", "), usage.metadata_used_bytes, usage.metadata_total_bytes,
            usage.metadata_used_percent, usage.metadata_free_bytes, usage.system_profiles.join(", "),
            usage.system_used_bytes, usage.system_total_bytes, usage.global_reserve_bytes, usage.allocation_ratio,
        );
        let _ = writeln!(
            text,
            "  {} B free inside allocated data chunks. {}",
            usage.data_free_in_allocated_chunks_bytes, usage.data_free_explanation
        );
        if let Some(suggestion) = &report.balance_suggestion {
            let _ = writeln!(text, "  Suggested command: {suggestion}");
        }
    }
    text
}

fn forecast_text<'a>(forecasts: impl Iterator<Item = &'a Forecast>) -> String {
    let mut text = String::new();
    for forecast in forecasts {
        let _ = writeln!(text, "{}", forecast.line);
    }
    text
}

fn lane_state_error(error: std::io::Error) -> String {
    format!("lane-states.json: {error}")
}

fn reclaim_text(rows: &[ReclaimRow<'_>]) -> String {
    if rows.is_empty() {
        return "No ledger lanes are available.\n".into();
    }
    let mut text = String::new();
    for row in rows {
        let age = row
            .age_days
            .map_or("age unknown".to_owned(), |days| format!("{days} days old"));
        text.push_str(&format!(
            "{:?}: {}, {age}, allocated {}, reclaimable {} ({})\n",
            row.lane,
            row.state,
            gib(row.allocated_bytes),
            gib(row.reclaimable_bytes),
            row.reason,
        ));
        for hit in row.protected_hits {
            text.push_str(&format!("  protected: {hit:?}\n"));
        }
    }
    text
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
                    figure.scanned_at.rfc3339_plus00()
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
        rule.expires_at.rfc3339_plus00(),
        rule.owner.class,
        rule.owner.label,
        rule.reason
    )
}

fn parse_hold_expiry(expires: &str) -> Result<Timestamp, String> {
    Timestamp::parse_rfc3339(expires)
        .map_err(|_| "hold expiry must be an RFC 3339 timestamp".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use oxidepm_adapter_guard::ledger::cache::{Accuracy, Figure, Reach};

    #[allow(dead_code)]
    mod cases {
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../oxidepm/crates/oxidepm-core/tests/fixtures/timestamp_cases.rs"
        ));
    }

    fn at(secs: i64, nanos: u32) -> Timestamp {
        Timestamp::from_unix(secs, nanos).unwrap()
    }

    fn parts(time: Timestamp) -> (i64, u32) {
        (time.unix_seconds(), time.subsec_nanos())
    }

    #[test]
    fn verbs_timestamp_formats_and_parsers_are_pinned() {
        const BASE: i64 = 1_796_906_096; // 2026-12-10T12:34:56Z
        let actor = ActorView {
            class: "human".into(),
            label: "ops".into(),
        };

        for (nanos, want_z, want_plus00) in [
            (0, "2026-12-10T12:34:56Z", "2026-12-10T12:34:56+00:00"),
            (
                120_000_000,
                "2026-12-10T12:34:56.120Z",
                "2026-12-10T12:34:56.120+00:00",
            ),
            (
                123_400_000,
                "2026-12-10T12:34:56.123400Z",
                "2026-12-10T12:34:56.123400+00:00",
            ),
            (
                123_456_780,
                "2026-12-10T12:34:56.123456780Z",
                "2026-12-10T12:34:56.123456780+00:00",
            ),
            (
                123_456_789,
                "2026-12-10T12:34:56.123456789Z",
                "2026-12-10T12:34:56.123456789+00:00",
            ),
        ] {
            let ts = at(BASE, nanos);
            let hold = HoldRule {
                tag: "build".into(),
                reason: "maint".into(),
                owner: actor.clone(),
                expires_at: ts,
            };
            assert_eq!(
                rule_line(&hold),
                format!("hold for tag build until {want_plus00} by human:ops: maint\n"),
                "nanos={nanos}"
            );

            let yield_rule = Yield {
                project: "proj".into(),
                slots: 2,
                until: Until::At(ts),
                started_at: ts,
                owner: actor.clone(),
            };
            assert_eq!(
                yield_line(&yield_rule),
                format!("yield for proj with 2 slot(s) per other project until {want_z}\n"),
                "nanos={nanos}"
            );

            let report = LedgerReport {
                lanes: std::collections::BTreeMap::from([(
                    "lane-a".into(),
                    ledger::LaneReport {
                        roots: Vec::new(),
                        figure: Some(Figure {
                            scanned_at: ts,
                            reach: Reach::Ok,
                            accuracy: Accuracy::Exact,
                            apparent_bytes: 1024,
                            allocated_bytes: 1024,
                            own_bytes: None,
                            shared_bytes: None,
                            files: 1,
                            directories: 1,
                            symlinks: 0,
                            skipped_mounts: 0,
                            unreadable_entries: 0,
                            filesystem: "ext4".into(),
                            notes: Vec::new(),
                            protected_hits: Vec::new(),
                            newest_modified: None,
                        }),
                        scanning: false,
                        orphan: false,
                        contains_lane: false,
                    },
                )]),
                priority_lowered: false,
            };
            let text = ledger_text(&report);
            assert!(
                text.contains(&format!("scanned {want_plus00}\n")),
                "nanos={nanos} text={text}"
            );
        }

        cases::check_timestamp_reader(cases::Profile::Strict, |text| {
            parse_hold_expiry(text).ok().map(parts)
        });

        cases::check_timestamp_reader(cases::Profile::Strict, |text| {
            match YieldCommand::parse(
                &["start", "proj", "--slots", "1", "--until", text],
                actor.clone(),
            )
            .ok()?
            {
                YieldCommand::Start {
                    until: Some(Until::At(at)),
                    ..
                } => Some(parts(at)),
                _ => None,
            }
        });
    }
}
