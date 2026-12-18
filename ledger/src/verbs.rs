use std::fmt::Write;
use std::io;
use std::path::Path;

use oxidepm_adapter_ledger::approval;
use oxidepm_adapter_ledger::decisions::{no_decision, number_arg, DecisionStatus, DecisionView};
use oxidepm_adapter_ledger::evidence::{Evidence, EvidenceLink};
use oxidepm_adapter_ledger::export;
use oxidepm_adapter_ledger::feeders::{self, Live};
use oxidepm_adapter_ledger::lint::removed_decisions;
use oxidepm_adapter_ledger::paging::page;
use oxidepm_adapter_ledger::proposals::ProposalApprovals;
use oxidepm_adapter_ledger::report::{self, HOUR_MS};
use oxidepm_adapter_ledger::report_inputs::Inputs;
use oxidepm_adapter_ledger::roads::RoadRequest;
use oxidepm_adapter_ledger::stage::StageApprovals;
use oxidepm_adapter_ledger::stale;
use oxidepm_adapter_ledger::{Change, Operation, Row, Store};
use oxidepm_adapter_proto::messages::{ActorView, InvokeParams};
use oxidepm_adapter_sdk::Host;
use serde::Serialize;
use serde_json::{json, Value};

const HELP: &str = "Usage: oxidepm ledger COMMAND [ARGUMENTS]\n\
    show NAME [--after ID]\n\
    export NAME --format json|md|bar|chat [--after ID] [--colour emoji] [--stage S]\n\
    report NAME [--since D] [--format md|json]\n\
    feeder set NAME FEEDER_ID SPEC_JSON\n\
    feeder remove NAME FEEDER_ID\n\
    feeder list NAME\n\
    stale [NAME] [--after LEDGER/ROW]\n\
    stage request NAME STAGE\n\
    stage sign-off NAME STAGE APPROVAL_ID\n\
    proposals [--offset N]\n\
    proposals show APPROVAL_ID\n\
    accept APPROVAL_ID\n\
    road new NAME --reason TEXT [--rows ROWS_JSON]\n\
    road undo NAME\n\
    add NAME ROW_JSON\n\
    set NAME ROW_JSON\n\
    undo NAME ID [--evidence LINK_JSON]\n\
    history NAME [--after SEQUENCE]\n\
    verify NAME\n\
    decision add NAME DATE TEXT [--link LINK]... [--removed TERM]...\n\
    decision list NAME [--after NUMBER]\n\
    decision show NAME NUMBER\n\
    decision supersede NAME NUMBER SUCCESSOR\n\
    decision import NAME [--] MARKDOWN_TEXT\n\
    lint NAME --decisions [--after NUMBER] [--] BRIEF_TEXT\n";

pub enum ReplyOutput {
    Stdout(Vec<String>),
    Stderr(&'static str),
}

pub struct Reply {
    pub output: ReplyOutput,
    pub data: Value,
    pub exit_code: i32,
}

impl Reply {
    fn ok(text: String, data: Value) -> Self {
        Self {
            output: ReplyOutput::Stdout(vec![text]),
            data,
            exit_code: 0,
        }
    }
}

pub fn execute(state: &Path, host: &Host, call: &InvokeParams) -> io::Result<Reply> {
    let args: Vec<_> = call.argv.iter().map(String::as_str).collect();
    let dry_run = call.dry_run;
    let actor = &call.actor;
    if matches!(args.as_slice(), [] | ["help" | "-h" | "--help"]) {
        return Ok(Reply::ok(HELP.into(), json!({"usage": HELP})));
    }
    if let ["stale", rest @ ..] = args.as_slice() {
        return stale_rows(state, rest);
    }
    if let [command @ ("proposals" | "accept"), rest @ ..] = args.as_slice() {
        let approvals = ProposalApprovals {
            actor,
            request: &|request| approval::send(host, request),
        };
        return match (*command, rest) {
            ("proposals", _) => proposals(state, &approvals, rest),
            ("accept", [id]) => accept_proposal(state, &approvals, id, dry_run),
            _ => Err(usage()),
        };
    }
    if let ["feeder", rest @ ..] = args.as_slice() {
        return feeder(state, host, rest, dry_run, actor);
    }
    if let ["road", rest @ ..] = args.as_slice() {
        return road(state, rest, dry_run, actor);
    }
    if let ["stage", rest @ ..] = args.as_slice() {
        return stage(
            state,
            &StageApprovals {
                host,
                actor,
                dry_run,
            },
            rest,
        );
    }
    let [command, name, rest @ ..] = args.as_slice() else {
        return Err(usage());
    };
    if *command == "decision" {
        let [ledger, options @ ..] = rest else {
            return Err(usage());
        };
        return decision(&Store::open(state, ledger)?, ledger, name, options, dry_run);
    }
    let store = Store::open(state, name)?;
    match (*command, rest) {
        ("export", _) => export_ledger(state, &store, host, rest),
        ("report", _) => report_ledger(state, &store, rest),
        ("add" | "set", [input]) => {
            let row = parse_json(input, "row")?;
            let change = if *command == "add" {
                Change::Add(row)
            } else {
                Change::Set(row)
            };
            update(&store, name, change, dry_run, actor)
        }
        ("undo", [id]) => update(&store, name, Change::Undo((*id).into()), dry_run, actor),
        ("undo", [id, "--evidence", input]) => {
            let evidence = parse_json(input, "evidence link")?;
            update(
                &store,
                name,
                Change::UndoWithEvidence((*id).into(), evidence),
                dry_run,
                actor,
            )
        }
        ("show", [] | ["--after", _]) => show(
            state,
            &store,
            host,
            name,
            rest.get(1).copied().unwrap_or(""),
        ),
        ("history", [] | ["--after", _]) => {
            let after = rest
                .get(1)
                .map_or(Ok(0), |value| value.parse::<u64>())
                .map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "--after requires a history sequence",
                    )
                })?;
            history(&store, name, after)
        }
        ("verify", []) => {
            let (records, decision_records) = store.verify()?;
            Ok(Reply::ok(
                format!("{name}: verified {records} history records and {decision_records} decision history records.\n"),
                json!({"name": name, "verified": true, "records": records, "decision_records": decision_records}),
            ))
        }
        ("lint", ["--decisions", rest @ ..]) => lint(&store, name, rest),
        _ => Err(usage()),
    }
}

fn report_ledger(state: &Path, store: &Store, args: &[&str]) -> io::Result<Reply> {
    let (pairs, remainder) = args.as_chunks::<2>();
    if !remainder.is_empty() {
        return Err(usage());
    }
    let (mut since, mut format) = (None, None);
    for &[flag, value] in pairs {
        match flag {
            "--since" if since.is_none() => since = Some(report::parse_since(value)?),
            "--format" if format.is_none() && matches!(value, "md" | "json") => {
                format = Some(value);
            }
            _ => return Err(usage()),
        }
    }
    let duration = since.unwrap_or(24 * HOUR_MS);
    let (ledger, decisions) = store.report_history().map_err(|error| {
        io::Error::new(error.kind(), "could not read ledger history for report")
    })?;
    let now = stale::now_ms();
    let inputs = Inputs::read(state, now.saturating_sub(duration), now);
    let report = report::build_report(&ledger, &decisions, &inputs, duration, now);
    let chunks = if format == Some("json") {
        export::json_stdout(&report)?
    } else {
        export::text_stdout(report::markdown(&report))
    }
    .ok_or_else(|| io::Error::other("report exceeds the stdout message limit"))?;
    Ok(Reply {
        output: ReplyOutput::Stdout(chunks),
        data: serde_json::to_value(&report)?,
        exit_code: 0,
    })
}

fn feeder(
    state: &Path,
    host: &Host,
    args: &[&str],
    dry_run: bool,
    actor: &ActorView,
) -> io::Result<Reply> {
    let (name, id, spec, action, note) = match args {
        ["set", name, id, input] => (
            name,
            id,
            Some(parse_json(input, "feeder")?),
            "set",
            "Ledger feeder set",
        ),
        ["remove", name, id] => (name, id, None, "remove", "Ledger feeder removed"),
        ["list", name] => {
            let feeders = Store::open(state, name)?.feeders()?;
            let mut text = format!("{name}: feeders\n");
            for (id, spec) in &feeders {
                writeln!(text, "{id}  {}", spec.kind()).expect("write to string");
            }
            return Ok(Reply::ok(text, json!({"name": name, "feeders": feeders})));
        }
        _ => return Err(usage()),
    };
    Store::open(state, name)?.change_feeder(id, spec, dry_run, actor)?;
    if !dry_run {
        // The change is already committed. A dropped audit note does not undo it.
        let _ = tokio::runtime::Handle::current().block_on(async {
            tokio::time::timeout(std::time::Duration::from_secs(5), host.audit_note(note)).await
        });
    }
    let text = if dry_run {
        format!("{name}: would {action} feeder {id}.\n")
    } else {
        format!("{name}: {note} ({id}).\n")
    };
    Ok(Reply::ok(
        text,
        json!({"name": name, "id": id, "dry_run": dry_run}),
    ))
}

fn export_ledger(state: &Path, store: &Store, host: &Host, args: &[&str]) -> io::Result<Reply> {
    let (pairs, remainder) = args.as_chunks::<2>();
    if !remainder.is_empty() {
        return Err(usage());
    }
    let (mut format, mut after, mut stage) = (None, None, None);
    let mut emoji = false;
    for &[flag, value] in pairs {
        match flag {
            "--format" if format.is_none() && matches!(value, "json" | "md" | "bar" | "chat") => {
                format = Some(value);
            }
            "--after" if after.is_none() => after = Some(value),
            "--stage" if stage.is_none() => stage = Some(value),
            "--colour" if !emoji && value == "emoji" => emoji = true,
            _ => return Err(usage()),
        }
    }
    let format = format.ok_or_else(usage)?;
    // Storage errors can include paths or malformed private data.
    let ledger = store
        .read()
        .map_err(|error| io::Error::new(error.kind(), "could not read ledger for export"))?;
    let now = stale::now_ms();
    let mut view = export::public_export(&ledger, now);
    let selection = view.select(stage, after)?;
    let rows = selection.row_ids().map(|id| &ledger.snapshot.rows[id]);
    let live =
        tokio::runtime::Handle::current().block_on(feeders::refresh(state, store, host, rows, now));
    view.set_live(&live);
    let selection = view.select(stage, after)?;
    let page = selection.page()?;
    let data = serde_json::to_value(&page)?;
    if format == "json" {
        let output = export::json_stdout(&page)?.map_or(
            ReplyOutput::Stderr(
                "A row exceeds the stdout message limit. Use oxidepm --json ledger export to read the result.\n",
            ),
            ReplyOutput::Stdout,
        );
        return Ok(Reply {
            output,
            data,
            exit_code: 0,
        });
    }
    let text = match format {
        "md" => export::markdown(&selection),
        "bar" => export::bar(&selection)?,
        "chat" => export::chat(&selection, emoji),
        _ => unreachable!("validated export format"),
    };
    Ok(Reply::ok(text, data))
}

fn proposals(state: &Path, approvals: &ProposalApprovals<'_>, args: &[&str]) -> io::Result<Reply> {
    match args {
        ["show", id] => {
            let preview = approvals.show(state, id)?;
            let mut text = format!("{}\n", format_proposal_line(&preview.approval));
            if let (Some(before), Some(after)) = (&preview.before, &preview.after) {
                writeln!(
                    text,
                    "Move: {} (step {}) to {} (step {}).",
                    before.state.as_str(),
                    before.step,
                    after.state.as_str(),
                    after.step
                )
                .expect("write to string");
            }
            if preview.locked == Some(true) {
                text.push_str("Row is locked. Only a human can change it.\n");
            }
            if let Some(refusal) = &preview.refusal {
                writeln!(text, "Move refused: {refusal}.").expect("write to string");
            }
            if !preview.evidence_added.is_empty() {
                text.push_str("Evidence to add\n");
                for link in &preview.evidence_added {
                    write_evidence(&mut text, link);
                }
            }
            text.push_str("Proposed payload\n");
            text.push_str(&serde_json::to_string_pretty(&preview.payload)?);
            text.push('\n');
            Ok(Reply::ok(text, serde_json::to_value(preview)?))
        }
        [] | ["--offset", _] => {
            let offset = args
                .get(1)
                .map_or(Ok(0), |value| value.parse())
                .map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "--offset requires an approval list offset",
                    )
                })?;
            let page = approvals.list(offset)?;
            let mut text = if page.proposals.is_empty() {
                String::from("No ledger proposals on this page.\n")
            } else {
                String::from("ID  STATE  SUBJECT  REQUESTER  EXPIRES\n")
            };
            for proposal in &page.proposals {
                writeln!(text, "{}", format_proposal_line(proposal)).expect("write to string");
            }
            if let Some(next) = page.next_offset {
                writeln!(text, "More approvals available with --offset {next}.")
                    .expect("write to string");
            }
            Ok(Reply::ok(text, serde_json::to_value(page)?))
        }
        _ => Err(usage()),
    }
}

fn accept_proposal(
    state: &Path,
    approvals: &ProposalApprovals<'_>,
    id: &str,
    dry_run: bool,
) -> io::Result<Reply> {
    let accepted = approvals.accept(state, id, dry_run)?;
    let row = &accepted.record.entry.row_id;
    let mut text = if accepted.already_applied {
        format!("Proposal {id} was already applied to row {row}.\n")
    } else {
        format!("Applied proposal {id} to row {row}.\n")
    };
    if let Some(warning) = &accepted.warning {
        writeln!(text, "{warning}").expect("write to string");
    } else {
        writeln!(text, "Consumed approval {id}.").expect("write to string");
    }
    let code = i32::from(accepted.warning.is_some());
    let mut reply = Reply::ok(text, serde_json::to_value(accepted)?);
    reply.exit_code = code;
    Ok(reply)
}

fn stage(state: &Path, approvals: &StageApprovals<'_>, args: &[&str]) -> io::Result<Reply> {
    match args {
        ["request", name, stage] => {
            let approval = approvals.request(&Store::open(state, name)?, stage)?;
            let id = approval["id"].as_str().expect("validated approval ID");
            let text = format!("Requested stage sign-off approval {id}.\n");
            Ok(Reply::ok(text, json!({"approval": approval})))
        }
        ["sign-off", name, stage, id] => {
            let record = approvals.sign_off(&Store::open(state, name)?, stage, id)?;
            let text = format!(
                "{name}: signed off stage {} with approval {id}.\n",
                stage.escape_debug()
            );
            Ok(Reply::ok(text, json!({"name": name, "record": record})))
        }
        _ => Err(usage()),
    }
}

fn road(state: &Path, args: &[&str], dry_run: bool, actor: &ActorView) -> io::Result<Reply> {
    let (name, record) = match args {
        ["new", name, options @ ..] => {
            let mut request = RoadRequest::default();
            let mut reason = None;
            let (pairs, remainder) = options.as_chunks::<2>();
            if !remainder.is_empty() {
                return Err(usage());
            }
            for &[option, value] in pairs {
                match option {
                    "--reason" if reason.is_none() => reason = Some(value),
                    "--rows" if request.rows.is_none() => {
                        request.rows = Some(parse_json(value, "rows")?);
                    }
                    _ => return Err(usage()),
                }
            }
            request.reason = reason
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "a new road requires --reason TEXT",
                    )
                })?
                .into();
            (
                *name,
                Store::open(state, name)?.road_new(request, dry_run, actor)?,
            )
        }
        ["undo", name] => (*name, Store::open(state, name)?.road_undo(dry_run, actor)?),
        _ => return Err(usage()),
    };
    let road = record.entry.road.as_ref().expect("road record");
    let verb = if record.entry.operation == Operation::RoadNew {
        "start road"
    } else {
        "undo road creation, back to road"
    };
    let action = if dry_run { "would" } else { "did" };
    let text = format!(
        "{name}: {action} {verb} {}: {}% to {}%.\n",
        road.to_version, road.before_percent, road.after_percent
    );
    Ok(Reply::ok(
        text,
        json!({"name": name, "dry_run": dry_run, "record": record}),
    ))
}

fn parse_json<T: serde::de::DeserializeOwned>(input: &str, label: &str) -> io::Result<T> {
    serde_json::from_str(input).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid {label} JSON: {error}"),
        )
    })
}

fn decision(
    store: &Store,
    name: &str,
    command: &str,
    args: &[&str],
    dry_run: bool,
) -> io::Result<Reply> {
    match (command, args) {
        ("add", [date, text, options @ ..]) => {
            let mut links = Vec::new();
            let mut terms = Vec::new();
            let (pairs, remainder) = options.as_chunks::<2>();
            if !remainder.is_empty() {
                return Err(usage());
            }
            for &[option, value] in pairs {
                let target = match option {
                    "--link" => &mut links,
                    "--removed" => &mut terms,
                    _ => return Err(usage()),
                };
                target.push(value.to_owned());
            }
            let decision =
                store.add_decision((*date).into(), (*text).into(), links, terms, dry_run)?;
            let action = if dry_run { "would add" } else { "added" };
            Ok(Reply::ok(
                format!("{name}: {action} decision {}.\n", decision.n),
                json!({"name": name, "decision": decision, "dry_run": dry_run}),
            ))
        }
        ("list", [] | ["--after", _]) => {
            let after = args.get(1).map_or(Ok(0), |n| number_arg(n))?;
            let decisions = store.read_decisions()?;
            let (page, more) = page(decisions.iter().filter(|decision| decision.n > after))?;
            let mut text = format!("{name}: decisions\n");
            let next_after = write_decisions(&mut text, &page, more);
            Ok(Reply::ok(
                text,
                json!({"name": name, "decisions": page, "next_after": next_after}),
            ))
        }
        ("show", [n]) => {
            let n = number_arg(n)?;
            let decisions = store.read_decisions()?;
            let decision = decisions.get(n).ok_or_else(|| no_decision(n))?;
            let mut text = String::new();
            write_decision(&mut text, decision);
            for link in decision.links {
                writeln!(text, "  {link}").expect("write to string");
            }
            Ok(Reply::ok(text, json!({"name": name, "decision": decision})))
        }
        ("supersede", [n, successor]) => {
            let (n, successor) = (number_arg(n)?, number_arg(successor)?);
            store.supersede_decision(n, successor, dry_run)?;
            let action = if dry_run {
                "would supersede"
            } else {
                "superseded"
            };
            Ok(Reply::ok(
                format!("{name}: {action} decision {n} with decision {successor}.\n"),
                json!({"name": name, "n": n, "successor": successor, "dry_run": dry_run}),
            ))
        }
        ("import", [text] | ["--", text]) => {
            let added = store.import_decisions(text, dry_run)?;
            let action = if dry_run { "would add" } else { "added" };
            Ok(Reply::ok(
                format!("{name}: {action} {added} decisions.\n"),
                json!({"name": name, "added": added, "dry_run": dry_run}),
            ))
        }
        _ => Err(usage()),
    }
}

fn lint(store: &Store, name: &str, args: &[&str]) -> io::Result<Reply> {
    let (after, brief) = match args {
        [brief] | ["--", brief] => (0, *brief),
        ["--after", after, brief] | ["--after", after, "--", brief] => (number_arg(after)?, *brief),
        _ => return Err(usage()),
    };
    let decisions = store.read_decisions()?;
    let (findings, more) =
        page(removed_decisions(&decisions, brief).filter(|decision| decision.n > after))?;
    let mut text = if findings.is_empty() {
        format!("{name}: no removed decision terms found.\n")
    } else {
        format!("{name}: removed decision terms found.\n")
    };
    let next_after = write_decisions(&mut text, &findings, more);
    Ok(Reply {
        output: ReplyOutput::Stdout(vec![text]),
        data: json!({"name": name, "findings": findings, "next_after": next_after}),
        exit_code: i32::from(!findings.is_empty()),
    })
}

fn write_decisions(text: &mut String, decisions: &[DecisionView<'_>], more: bool) -> Option<u64> {
    for &decision in decisions {
        write_decision(text, decision);
    }
    let next = more.then(|| decisions.last().expect("nonempty page").n);
    if let Some(next) = next {
        writeln!(text, "More decisions available with --after {next}.").expect("write to string");
    }
    next
}

fn write_decision(text: &mut String, decision: DecisionView<'_>) {
    let status = match decision.status {
        DecisionStatus::Active => "active",
        DecisionStatus::Superseded => "superseded",
        DecisionStatus::Removed => "removed",
    };
    write!(text, "Decision {} ({status}", decision.n).expect("write to string");
    if let Some(successor) = decision.successor {
        write!(text, " by {successor}").expect("write to string");
    }
    if let Some(date) = decision.date {
        write!(text, ", {date}").expect("write to string");
    }
    writeln!(text, ") {}", decision.text).expect("write to string");
}

fn update(
    store: &Store,
    name: &str,
    change: Change,
    dry_run: bool,
    actor: &ActorView,
) -> io::Result<Reply> {
    let record = store.change_as(change, dry_run, actor)?;
    let action = operation(record.entry.operation);
    let text = if dry_run {
        format!("{name}: would {action} row {}.\n", record.entry.row_id)
    } else {
        format!(
            "{name}: recorded {action} of row {}.\n",
            record.entry.row_id
        )
    };
    Ok(Reply::ok(
        text,
        json!({"name": name, "dry_run": dry_run, "record": record}),
    ))
}

#[derive(Serialize)]
struct ShowRow<'a> {
    #[serde(flatten)]
    row: &'a Row,
    live: Option<&'a Live>,
}

fn show(state: &Path, store: &Store, host: &Host, name: &str, after: &str) -> io::Result<Reply> {
    let ledger = store.read()?;
    let snapshot = &ledger.snapshot;
    let progress = snapshot.percent();
    let (rows, more) = page(snapshot.rows.values().filter(|row| row.id.as_str() > after))?;
    let now = stale::now_ms();
    let live = tokio::runtime::Handle::current().block_on(feeders::refresh(
        state,
        store,
        host,
        rows.iter().copied(),
        now,
    ));
    let rows: Vec<_> = rows
        .into_iter()
        .map(|row| ShowRow {
            live: live.get(row.id.as_str()),
            row,
        })
        .collect();
    let next_after = more.then(|| rows.last().expect("nonempty page").row.id.as_str());
    let mut text = format!(
        "{name}: {progress}% complete (road {})\n",
        snapshot.road_version
    );
    let jump = ledger.road_jump();
    if let Some(jump) = &jump {
        let reason: String = jump
            .reason
            .chars()
            .flat_map(char::escape_debug)
            .take(200)
            .collect();
        writeln!(
            text,
            "Road {} started: {}% to {}% ({reason}), approved by {}",
            jump.road_version, jump.before_percent, jump.after_percent, jump.approved_by
        )
        .expect("write to string");
    }
    let mut stale_rows = Vec::new();
    for ShowRow { row, live } in &rows {
        let state = row.state.as_str();
        let title: String = row
            .title
            .chars()
            .flat_map(char::escape_debug)
            .take(100)
            .collect();
        let marker = if let Some(item) = ledger.stale_row(name, row, now) {
            stale_rows.push(item);
            " [stale]"
        } else {
            ""
        };
        writeln!(
            text,
            "{}  {state}  {}/10  {title}{marker}",
            row.id, row.steps
        )
        .expect("write to string");
        if let Some(live) = live {
            writeln!(text, "  {}", live.value).expect("write to string");
        }
        for evidence in &row.evidence {
            match evidence {
                Evidence::Legacy(link) => {
                    if let Some(n) = link
                        .strip_prefix("decision:")
                        .and_then(|n| number_arg(n.trim()).ok())
                    {
                        writeln!(text, "  decision: {n}").expect("write to string");
                    }
                }
                Evidence::Link(link) => write_evidence(&mut text, link),
            }
        }
    }
    if let Some(next) = next_after {
        writeln!(text, "More rows available with --after {next}.").expect("write to string");
    }
    Ok(Reply::ok(
        text,
        json!({
            "name": name, "road_version": snapshot.road_version, "percent": progress,
            "road_jump": jump, "rows": rows, "stale_rows": stale_rows, "next_after": next_after
        }),
    ))
}

fn stale_rows(state: &Path, args: &[&str]) -> io::Result<Reply> {
    let (name, after) = match args {
        [] => (None, None),
        [name] if *name != "--after" => (Some(*name), None),
        ["--after", cursor] => (None, Some(*cursor)),
        [name, "--after", cursor] => (Some(*name), Some(*cursor)),
        _ => return Err(usage()),
    };
    let page = stale::list(state, name, after, stale::now_ms())?;
    let mut text = if page.rows.is_empty() {
        String::from("No stale rows.\n")
    } else {
        String::from("Stale rows\n")
    };
    for row in &page.rows {
        writeln!(
            text,
            "{}  last moved {}  threshold {} days",
            row.cursor(),
            row.last_moved,
            row.stale_after_days
        )
        .expect("write to string");
    }
    if let Some(next) = &page.next_after {
        writeln!(text, "More rows available with --after {next}.").expect("write to string");
    }
    Ok(Reply::ok(text, serde_json::to_value(page)?))
}

fn history(store: &Store, name: &str, after: u64) -> io::Result<Reply> {
    let ledger = store.read()?;
    let (entries, more) = page(
        ledger
            .records
            .iter()
            .filter(|record| record.entry.sequence > after)
            .map(|record| (record, ledger.proposal_record(record.entry.sequence))),
    )?;
    let next_after = more.then(|| entries.last().expect("nonempty page").0.entry.sequence);
    let mut text = format!("{name}: {} history records\n", ledger.snapshot.history_len);
    let mut records = Vec::with_capacity(entries.len());
    let mut proposal_records = Vec::new();
    for (record, proposal) in entries {
        records.push(record);
        let entry = &record.entry;
        if let Some(sign_off) = &entry.stage_sign_off {
            writeln!(
                text,
                "#{}  sign-off  {}  {}",
                entry.sequence,
                sign_off.stage.escape_debug(),
                sign_off.approval_id,
            )
            .expect("write to string");
            continue;
        }
        if let Some(road) = &entry.road {
            writeln!(
                text,
                "#{}  {}  road {}: {}% to {}%",
                entry.sequence,
                operation(entry.operation),
                road.to_version,
                road.before_percent,
                road.after_percent,
            )
            .expect("write to string");
            continue;
        }
        writeln!(
            text,
            "#{}  {}  {}",
            entry.sequence,
            operation(entry.operation),
            entry.row_id
        )
        .expect("write to string");
        if let Some(link) = &entry.evidence {
            write_evidence(&mut text, link);
        }
        if let Some(proposal) = proposal {
            proposal_records.push(proposal);
            writeln!(
                text,
                "  Applied proposal {} from {}, approved by {}.",
                proposal.entry.approval_id, proposal.entry.requester, proposal.entry.decider,
            )
            .expect("write to string");
        }
    }
    if let Some(next) = next_after {
        writeln!(text, "More records available with --after {next}.").expect("write to string");
    }
    let mut result = json!({"name": name, "records": records, "next_after": next_after});
    if !proposal_records.is_empty() {
        result["proposal_records"] = json!(proposal_records);
    }
    Ok(Reply::ok(text, result))
}

fn write_evidence(text: &mut String, link: &EvidenceLink) {
    write!(
        text,
        "  {}: {}",
        link.kind.as_str(),
        link.reference.escape_debug()
    )
    .expect("write to string");
    if let Some(verification) = link.verification {
        write!(text, " ({})", verification.as_str()).expect("write to string");
    }
    text.push('\n');
}

fn operation(op: Operation) -> &'static str {
    match op {
        Operation::Add => "add",
        Operation::Set => "set",
        Operation::Undo => "undo",
        Operation::SignOff => "sign-off",
        Operation::RoadNew => "road-new",
        Operation::RoadUndo => "road-undo",
    }
}

fn usage() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, HELP)
}

fn format_proposal_line(proposal: &oxidepm_adapter_ledger::proposals::ProposalSummary) -> String {
    format!(
        "{}  {}  {}  {}  {}",
        proposal.id,
        proposal.state.as_str(),
        proposal.subject,
        proposal.requester,
        proposal.expires_at.rfc3339_plus00(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use oxidepm_adapter_ledger::proposals::ProposalSummary;
    use oxidepm_core::approval::ApprovalState;

    fn at(secs: i64, nanos: u32) -> oxidepm_time::Timestamp {
        oxidepm_time::Timestamp::from_unix(secs, nanos).unwrap()
    }

    #[test]
    fn proposal_summary_pins_plus00_text_and_auto_si_z_json() {
        const BASE: i64 = 1_796_906_096; // 2026-12-10T12:34:56Z
        for (nanos, want_plus00, want_z) in [
            (0, "2026-12-10T12:34:56+00:00", "2026-12-10T12:34:56Z"),
            (
                120_000_000,
                "2026-12-10T12:34:56.120+00:00",
                "2026-12-10T12:34:56.120Z",
            ),
            (
                123_400_000,
                "2026-12-10T12:34:56.123400+00:00",
                "2026-12-10T12:34:56.123400Z",
            ),
            (
                123_456_780,
                "2026-12-10T12:34:56.123456780+00:00",
                "2026-12-10T12:34:56.123456780Z",
            ),
            (
                123_456_789,
                "2026-12-10T12:34:56.123456789+00:00",
                "2026-12-10T12:34:56.123456789Z",
            ),
        ] {
            let summary = ProposalSummary {
                id: "apr_0123456789abcdef0123456789abcdef".into(),
                state: ApprovalState::Pending,
                subject: "move row R-1".into(),
                requester: "ai:planner".into(),
                expires_at: at(BASE, nanos),
            };
            assert_eq!(
                format_proposal_line(&summary),
                format!(
                    "apr_0123456789abcdef0123456789abcdef  pending  move row R-1  ai:planner  {want_plus00}"
                ),
                "nanos={nanos}"
            );
            let val = serde_json::to_value(&summary).unwrap();
            assert_eq!(val["expires_at"], want_z, "nanos={nanos}");
        }
    }

    #[test]
    fn history_emits_an_oversized_road_entry_as_a_single_page_without_panicking() {
        use oxidepm_adapter_ledger::roads::RoadRequest;
        use oxidepm_adapter_ledger::{Change, Row, RowState};
        use oxidepm_adapter_proto::messages::ActorView;

        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path(), "release").unwrap();
        let make_row = |id: String, title: String| Row {
            id,
            title,
            group: "Release".into(),
            stage: "Build".into(),
            weight: 1,
            steps: 0,
            state: RowState::Open,
            detail_public: String::new(),
            detail_private: String::new(),
            locked: false,
            updated_by: "operator".into(),
            updated_at: 1,
            depends_on: Vec::new(),
            evidence: Vec::new(),
            feeder: None,
            last_moved: None,
            stale_after_days: None,
        };
        let padding = "x".repeat(400);
        for n in 0..260 {
            let row = make_row(format!("row{n:03}"), format!("Row {n:03} {padding}"));
            store.change(Change::Add(row), false).unwrap();
        }
        let actor = ActorView {
            class: "human".into(),
            label: "operator".into(),
        };
        let road = store
            .road_new(
                RoadRequest {
                    reason: "Large road redraw".into(),
                    rows: None,
                },
                false,
                &actor,
            )
            .unwrap();
        // Add one more record after the oversized road record so `more == true`.
        let tail = make_row("tail".into(), "Tail".into());
        store.change(Change::Add(tail), false).unwrap();
        let reply = history(&store, "release", road.entry.sequence - 1).unwrap();
        assert_eq!(reply.data["records"].as_array().unwrap().len(), 1);
        assert_eq!(reply.data["next_after"], json!(road.entry.sequence));
    }
}
