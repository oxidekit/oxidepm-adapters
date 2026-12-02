use std::fmt::{self, Write};

use super::{Items, LastMove, Progress, Report, HOUR_MS};
use crate::decisions::ReportDecisionKind;
use crate::event_time::display_time;
use crate::export::state_word;
use crate::report_inputs::{Input, InputData};

pub fn markdown(report: &Report<'_>) -> String {
    let mut text = String::new();
    render(report, &mut text).expect("write to string");
    text
}

fn render(report: &Report<'_>, out: &mut String) -> fmt::Result {
    let window = &report.window;
    writeln!(
        out,
        "# Ledger report\n\nWindow from {} to {} (UTC).",
        display_time(window.since),
        display_time(window.until),
    )?;
    if report.road.changes.is_empty()
        && report.moved_rows.is_empty()
        && report.stage_closes.is_empty()
        && report.decisions.is_empty()
    {
        writeln!(out)?;
        let hours = window.duration_ms / HOUR_MS;
        if window.unplaced_events > 0 {
            write!(out, "No events could be placed in the last {hours} h. ")?;
        } else if !matches!(window.last_move, LastMove::None) {
            write!(out, "Nothing moved in the last {hours} h. ")?;
        }
        match window.last_move {
            LastMove::None => writeln!(out, "No moves recorded.")?,
            LastMove::Unknown => writeln!(out, "Last move time unknown.")?,
            LastMove::Known(at) => writeln!(out, "Last move: {}.", display_time(at))?,
        }
    }
    if window.unplaced_events > 0 {
        writeln!(
            out,
            "\nThe window could not place {} events.",
            window.unplaced_events
        )?;
    }

    writeln!(
        out,
        "\n## Road\n\nCurrent progress is {}%.",
        report.road.percent_now
    )?;
    if let Some(opening) = report.road.percent_at_start {
        writeln!(out, "Progress at the start of the window was {opening}%.")?;
    }
    if let Some(reason) = &report.road.opening_unknown {
        writeln!(
            out,
            "Progress at the start of the window is unknown because {reason}."
        )?;
    }
    table(
        out,
        &report.road.changes,
        "| Time | Road versions | Progress | Reason |\n| --- | --- | --- | --- |",
        "No road changes in the window.",
        |out, road| {
            writeln!(
                out,
                "| {} | {} → {} | {}% → {}% | {} |",
                time(road.at),
                road.from_version,
                road.to_version,
                road.before_percent,
                road.after_percent,
                cell(&road.reason),
            )
        },
    )?;

    writeln!(out, "\n## Moved rows")?;
    table(
        out,
        &report.moved_rows,
        "| Time | Row | Before | After | Evidence |\n| --- | --- | --- | --- | --- |",
        "No row movements in the window.",
        |out, row| {
            let mut evidence = row
                .evidence
                .items
                .iter()
                .map(|link| match link.reference {
                    Some(reference) => format!("{} {}", link.kind.as_str(), cell(reference)),
                    None => link.kind.as_str().to_owned(),
                })
                .collect::<Vec<_>>();
            if row.evidence.more > 0 {
                evidence.push(format!("+{} more", row.evidence.more));
            }
            writeln!(
                out,
                "| {} | {} | {} | {} | {} |",
                time(row.at),
                cell(row.id),
                progress(row.before.as_ref()),
                progress(row.after.as_ref()),
                evidence.join(", "),
            )
        },
    )?;

    writeln!(out, "\n## Stage closes")?;
    table(
        out,
        &report.stage_closes,
        "| Time | Stage |\n| --- | --- |",
        "No stage closes in the window.",
        |out, close| writeln!(out, "| {} | {} |", time(close.at), cell(&close.stage)),
    )?;

    writeln!(out, "\n## Decisions")?;
    table(
        out,
        &report.decisions,
        "| Time | Number | Change | Text |\n| --- | --- | --- | --- |",
        "No decision changes in the window.",
        |out, item| {
            let change = match item.change {
                ReportDecisionKind::Added => "added",
                ReportDecisionKind::Superseded => "superseded",
            };
            writeln!(
                out,
                "| {} | {} | {change} | {} |",
                time(item.at),
                item.number,
                cell(&item.text),
            )
        },
    )?;

    writeln!(out, "\n## Stale rows")?;
    table(
        out,
        &report.stale_rows,
        "| Row | Last move | Stale after |\n| --- | --- | --- |",
        "No stale rows.",
        |out, row| {
            writeln!(
                out,
                "| {} | {} | {} d |",
                cell(&row.id),
                display_time(row.last_moved),
                row.stale_after_days
            )
        },
    )?;

    operator_input(out, "Sentinel", report.sentinel, |out, sentinel| {
        writeln!(
            out,
            "{} warning and {} critical. {} open, {} resolved, {} wrong.",
            sentinel.by_severity.warning,
            sentinel.by_severity.critical,
            sentinel.by_status.open,
            sentinel.by_status.resolved,
            sentinel.by_status.wrong,
        )?;
        if !sentinel.ids.is_empty() {
            let ids = sentinel.ids.iter().map(|id| cell(id)).collect::<Vec<_>>();
            writeln!(out, "Item IDs shown are {}.", ids.join(", "))?;
            more(out, sentinel.more_ids)?;
        }
        Ok(())
    })?;
    operator_input(out, "Artifacts", report.artifacts, |out, artifacts| {
        writeln!(
            out,
            "{} added, {} quarantined, {} verification mismatches.",
            artifacts.added, artifacts.quarantined, artifacts.verify_mismatches,
        )
    })?;
    operator_input(out, "Questions", report.questions, |out, questions| {
        if questions.open.is_empty() {
            return writeln!(out, "No open questions.");
        }
        writeln!(out, "\n| ID | Question | Default |\n| --- | --- | --- |")?;
        for question in &questions.open {
            writeln!(
                out,
                "| {} | {} | {} |",
                cell(&question.id),
                cell(&question.text),
                cell(&question.default),
            )?;
        }
        more(out, questions.more)
    })
}

fn operator_input<T>(
    out: &mut String,
    heading: &str,
    input: &Input<T>,
    provided: impl FnOnce(&mut String, &T) -> fmt::Result,
) -> fmt::Result {
    writeln!(
        out,
        "\n## {heading}\n\nData {}.",
        crate::report_inputs::SOURCE
    )?;
    match &input.data {
        InputData::Provided(data) => provided(out, data),
        InputData::NotProvided => writeln!(out, "Input not provided."),
        InputData::Stale => writeln!(
            out,
            "Input marked stale_input because the file time is outside the window."
        ),
        InputData::Invalid => writeln!(
            out,
            "Input marked invalid_input because the file could not be used."
        ),
    }
}

fn table<T>(
    out: &mut String,
    items: &Items<T>,
    header: &str,
    empty: &str,
    row: impl Fn(&mut String, &T) -> fmt::Result,
) -> fmt::Result {
    if items.is_empty() {
        return writeln!(out, "\n{empty}");
    }
    writeln!(out, "\n{header}")?;
    for item in &items.items {
        row(out, item)?;
    }
    more(out, items.more)
}

fn more(out: &mut String, count: usize) -> fmt::Result {
    if count > 0 {
        writeln!(out, "\n+{count} more")?;
    }
    Ok(())
}

fn time(at: Option<u64>) -> String {
    at.map_or_else(|| "time unknown".into(), display_time)
}

fn progress(value: Option<&Progress>) -> String {
    value.map_or_else(
        || "—".into(),
        |value| format!("{} ({}/10)", state_word(value.state), value.steps),
    )
}

fn cell(value: &str) -> String {
    let mut escaped = String::new();
    for ch in value.chars() {
        if matches!(
            ch,
            '\\' | '|' | '&' | '<' | '>' | '`' | '*' | '_' | '[' | ']' | '~' | '!'
        ) {
            escaped.push('\\');
        }
        escaped.push(ch);
    }
    escaped
}
