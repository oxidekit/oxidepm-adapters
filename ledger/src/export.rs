//! The public projection of a ledger.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fmt::Write;
use std::io;

use oxidepm_adapter_proto::limits::Limits;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::evidence::{Evidence, EvidenceKind, EvidenceLink};
use crate::feeders::{Live, LiveValue};
use crate::paging::{page_by_size, PAGE_ITEMS};
use crate::row::check_id;
use crate::stale::DAY_MS;
use crate::{Ledger, Row, RowState};

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PublicExport<'a> {
    schema_version: u8,
    name: &'a str,
    generated_at: u64,
    road_version: u32,
    percent: u8,
    finished_rows: u64,
    #[serde(borrow, deserialize_with = "Deserialize::deserialize")]
    road_jump: Option<PublicRoadJump<'a>>,
    #[serde(borrow)]
    rows: Vec<PublicRow<'a>>,
    #[serde(borrow, deserialize_with = "Deserialize::deserialize")]
    next_after: Option<&'a str>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PublicRow<'a> {
    id: &'a str,
    title: &'a str,
    group: &'a str,
    stage: &'a str,
    state: RowState,
    steps: u8,
    weight: u32,
    depends_on: Cow<'a, [String]>,
    detail_public: &'a str,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    stale: Option<PublicStale>,
    #[serde(borrow)]
    evidence: Vec<PublicEvidence<'a>>,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    live: Option<LiveValue>,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct PublicRoadJump<'a> {
    before_percent: u8,
    after_percent: u8,
    reason: &'a str,
    at: u64,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct PublicStale {
    since_days: u64,
    after_days: u32,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PublicEvidence<'a> {
    pub(crate) kind: EvidenceKind,
    #[serde(rename = "ref", borrow, deserialize_with = "Deserialize::deserialize")]
    pub(crate) reference: Option<&'a str>,
}

pub fn public_export(ledger: &Ledger, now: u64) -> PublicExport<'_> {
    let snapshot = &ledger.snapshot;
    let road_jump = ledger.latest_road_entry().and_then(|entry| {
        let road = entry.road.as_ref()?;
        Some(PublicRoadJump {
            before_percent: road.before_percent,
            after_percent: road.after_percent,
            reason: &road.reason,
            at: entry.moved_at?,
        })
    });
    let mut rows: Vec<_> = snapshot
        .rows
        .values()
        .map(|row| {
            let Row {
                id,
                title,
                group,
                stage,
                state,
                steps,
                weight,
                depends_on,
                detail_public,
                evidence,
                detail_private: _,
                locked: _,
                updated_by: _,
                updated_at: _,
                feeder: _,
                last_moved: _,
                stale_after_days: _,
            } = row;
            let stale = ledger
                .stale_row(&ledger.name, row, now)
                .map(|stale| PublicStale {
                    since_days: now.saturating_sub(stale.last_moved) / DAY_MS,
                    after_days: stale.stale_after_days,
                });
            let evidence = evidence
                .iter()
                .filter_map(|evidence| match evidence {
                    Evidence::Link(link) => Some(public_evidence(link)),
                    Evidence::Legacy(_) => None,
                })
                .collect();
            PublicRow {
                id,
                title,
                group,
                stage,
                state: *state,
                steps: *steps,
                weight: *weight,
                depends_on: Cow::Borrowed(depends_on),
                detail_public,
                stale,
                evidence,
                live: None,
            }
        })
        .collect();
    rows.sort_unstable_by_key(|row| (row.stage, row.id));
    PublicExport {
        schema_version: 1,
        name: &ledger.name,
        generated_at: now,
        road_version: snapshot.road_version,
        percent: snapshot.percent(),
        finished_rows: snapshot.finished_rows,
        road_jump,
        rows,
        next_after: None,
    }
}

pub(crate) fn public_evidence(link: &EvidenceLink) -> PublicEvidence<'_> {
    let reference = link.reference.as_str();
    let public_ref = allows_public_ref(link.kind, reference);
    PublicEvidence {
        kind: link.kind,
        reference: public_ref.then_some(reference),
    }
}

fn allows_public_ref(kind: EvidenceKind, reference: &str) -> bool {
    matches!(kind, EvidenceKind::Commit | EvidenceKind::Decision) && public_token(reference)
}

pub(crate) fn public_token(value: &str) -> bool {
    (1..=64).contains(&value.len())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._:-".contains(&byte))
}

const STDOUT_BYTES: usize = Limits::PROTOCOL_1.invoke_output_frame;
const TEXT_ROWS: usize = 60;
const TOOLTIP_CHARS: usize = 1024;

pub struct Selection<'view, 'data> {
    export: &'view PublicExport<'data>,
    rows: &'view [PublicRow<'data>],
}

impl<'data> PublicExport<'data> {
    /// Read a complete export assembled from one or more pages.
    pub fn from_complete_json(value: &'data Value) -> Option<Self> {
        let export = Self::deserialize(value).ok()?;
        let valid = export.schema_version == 1
            && check_id(export.name).is_ok()
            && export.road_version > 0
            && export.percent <= 100
            && export.next_after.is_none()
            && export.road_jump.is_none_or(|jump| {
                jump.before_percent <= 100
                    && jump.after_percent <= 100
                    && (1..=1024).contains(&jump.reason.chars().count())
            })
            && export.rows.iter().all(PublicRow::valid);
        valid.then_some(export)
    }

    pub fn name(&self) -> &str {
        self.name
    }

    pub fn percent(&self) -> u8 {
        self.percent
    }

    pub fn set_live(&mut self, readings: &BTreeMap<&str, Live>) {
        for row in &mut self.rows {
            row.live = readings.get(row.id).map(|reading| reading.value);
        }
    }

    pub fn select(
        &self,
        stage: Option<&str>,
        after: Option<&str>,
    ) -> io::Result<Selection<'_, 'data>> {
        let mut rows = self.rows.as_slice();
        if let Some(stage) = stage {
            let start = rows.partition_point(|row| row.stage < stage);
            let end = rows.partition_point(|row| row.stage <= stage);
            rows = &rows[start..end];
        }
        if let Some(after) = after {
            check_id(after)?;
            let index = rows.iter().position(|row| row.id == after).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "--after must name a row in the selected export",
                )
            })?;
            rows = &rows[index + 1..];
        }
        Ok(Selection { export: self, rows })
    }

    fn with_rows(&self, rows: Vec<PublicRow<'data>>, next_after: Option<&'data str>) -> Self {
        Self {
            schema_version: self.schema_version,
            name: self.name,
            generated_at: self.generated_at,
            road_version: self.road_version,
            percent: self.percent,
            finished_rows: self.finished_rows,
            road_jump: self.road_jump,
            rows,
            next_after,
        }
    }

    fn heading(&self) -> String {
        format!(
            "{}: {}% (road {})",
            self.name, self.percent, self.road_version
        )
    }
}

impl PublicRow<'_> {
    fn valid(&self) -> bool {
        check_id(self.id).is_ok()
            && !self.title.is_empty()
            && self.steps <= 10
            && self.weight > 0
            && self.depends_on.iter().all(|id| check_id(id).is_ok())
            && self.stale.as_ref().is_none_or(|stale| stale.after_days > 0)
            && self.evidence.iter().all(|evidence| {
                evidence
                    .reference
                    .is_none_or(|reference| allows_public_ref(evidence.kind, reference))
            })
            && self.live.is_none_or(|live| live.counts_within_bounds())
    }
}

impl<'data> Selection<'_, 'data> {
    pub fn row_ids(&self) -> impl Iterator<Item = &'data str> + '_ {
        self.rows.iter().take(PAGE_ITEMS).map(|row| row.id)
    }

    pub fn page(&self) -> io::Result<PublicExport<'data>> {
        // Reserve space for the longest possible cursor, the page metadata and the newline.
        let metadata = self.export.with_rows(Vec::new(), None);
        let budget = STDOUT_BYTES - json(&metadata)?.len() - 66;
        let (mut rows, mut more) = page_by_size(self.rows.iter(), budget, |row| {
            Ok(escape_json_controls(serde_json::to_string(row)?).len())
        })?;
        if rows.is_empty() && !self.rows.is_empty() {
            // Every stored row fits in a structured reply. Advance even when a single row
            // plus the metadata is too large for one stdout message.
            rows.push(&self.rows[0]);
            more = self.rows.len() > 1;
        }
        let next_after = more.then(|| rows.last().expect("nonempty page").id);
        Ok(self
            .export
            .with_rows(rows.into_iter().cloned().collect(), next_after))
    }
}

pub fn json(page: &impl Serialize) -> io::Result<String> {
    let mut text = escape_json_controls(serde_json::to_string(page)?);
    text.push('\n');
    Ok(text)
}

/// The CLI prints a newline between stdout messages. A page that cannot fit in
/// one message can still be relayed at JSON line boundaries. If a single field
/// exceeds that limit, the structured result carries the complete page.
pub fn json_stdout(page: &impl Serialize) -> io::Result<Option<Vec<String>>> {
    let compact = json(page)?;
    if compact.len() <= STDOUT_BYTES {
        return Ok(Some(vec![compact]));
    }
    let pretty = serde_json::to_string_pretty(page)?;
    Ok(split_stdout(
        pretty
            .lines()
            .map(|line| escape_json_controls(line.to_owned())),
    ))
}

pub fn text_stdout(text: String) -> Option<Vec<String>> {
    if text.len() <= STDOUT_BYTES {
        return Some(vec![text]);
    }
    split_stdout(text.lines().map(str::to_owned))
}

fn split_stdout(lines: impl Iterator<Item = String>) -> Option<Vec<String>> {
    let mut chunks = Vec::new();
    let mut chunk = String::new();
    for line in lines {
        if line.len() >= STDOUT_BYTES {
            return None;
        }
        if chunk.len() + line.len() + 1 > STDOUT_BYTES {
            chunks.push(std::mem::take(&mut chunk));
        }
        writeln!(chunk, "{line}").expect("write to string");
    }
    chunks.push(chunk);
    Some(chunks)
}

fn escape_json_controls(text: String) -> String {
    if !text.chars().any(char::is_control) {
        return text;
    }
    // JSON already escapes C0 controls. Escape DEL and C1 so the terminal relay
    // preserves the original data when the recipient parses this JSON.
    let mut escaped = String::with_capacity(text.len());
    for ch in text.chars() {
        if ch.is_control() {
            write!(escaped, "\\u{:04x}", u32::from(ch)).expect("write to string");
        } else {
            escaped.push(ch);
        }
    }
    escaped
}

pub fn markdown(selection: &Selection<'_, '_>) -> String {
    let mut text = format!("# {}\n\n", selection.export.heading());
    if let Some(jump) = &selection.export.road_jump {
        writeln!(text, "{}\n", jump_line(jump, true)).expect("write to string");
    }
    text.push_str(
        "| ID | Title | Stage | State | Dots | Progress |\n| --- | --- | --- | --- | --- | --- |\n",
    );
    append_rows(&mut text, selection.rows, STDOUT_BYTES, str::len, |row| {
        format!(
            "| {} | {} | {} | {} | {} | {}% |",
            visible(row.id, usize::MAX, true),
            title_and_detail(row, true),
            visible(row.stage, usize::MAX, true),
            state_word(row.state),
            dots(row, false),
            row.steps * 10,
        )
    });
    text
}

#[derive(Serialize)]
struct Widget {
    text: String,
    tooltip: String,
    class: &'static str,
    percentage: u8,
}

pub fn bar(selection: &Selection<'_, '_>) -> io::Result<String> {
    let export = selection.export;
    let mut tooltip = format!("{}\n", export.heading());
    if let Some(jump) = &export.road_jump {
        // Keep room for a summary of the rows even if the reason has many escapes.
        let line = jump_line(jump, false);
        tooltip.push_str(&visible(&line, 300, false));
        tooltip.push('\n');
    }
    append_rows(
        &mut tooltip,
        selection.rows,
        TOOLTIP_CHARS,
        |text| text.chars().count(),
        |row| chat_row(row, false),
    );
    tooltip.pop(); // trailing newline

    let class = if export.rows.is_empty() {
        "idle"
    } else if export.road_jump.is_some_and(|jump| {
        jump.before_percent.saturating_sub(jump.after_percent) >= 10
            && export.generated_at >= jump.at
            && export.generated_at - jump.at < DAY_MS
    }) {
        "crit"
    } else if export.rows.iter().any(|row| row.stale.is_some()) {
        "warn"
    } else {
        "ok"
    };
    let mut output = serde_json::to_string(&Widget {
        text: format!("{} {}%", export.name, export.percent),
        tooltip,
        class,
        percentage: export.percent,
    })?;
    output.push('\n');
    Ok(output)
}

pub fn chat(selection: &Selection<'_, '_>, emoji: bool) -> String {
    let mut text = format!("{}\n", selection.export.heading());
    append_rows(&mut text, selection.rows, STDOUT_BYTES, str::len, |row| {
        chat_row(row, emoji)
    });
    text
}

fn chat_row(row: &PublicRow<'_>, emoji: bool) -> String {
    format!(
        "{} {} {} [{}] {}",
        row.id,
        dots(row, emoji),
        state_word(row.state),
        visible(row.stage, usize::MAX, false),
        title_and_detail(row, false),
    )
}

fn append_rows(
    out: &mut String,
    rows: &[PublicRow<'_>],
    limit: usize,
    measure: impl Fn(&str) -> usize,
    render: impl Fn(&PublicRow<'_>) -> String,
) {
    let mut used = measure(out);
    let mut shown = 0;
    for row in rows.iter().take(TEXT_ROWS) {
        let line = render(row);
        let length = measure(&line) + 1;
        let remaining = rows.len() - shown - 1;
        let suffix = if remaining == 0 {
            0
        } else {
            more_rows(remaining).len()
        };
        if used + length + suffix > limit {
            break;
        }
        writeln!(out, "{line}").expect("write to string");
        used += length;
        shown += 1;
    }
    if shown < rows.len() {
        out.push_str(&more_rows(rows.len() - shown));
    }
}

fn more_rows(remaining: usize) -> String {
    format!("+{remaining} more rows\n")
}

fn jump_line(jump: &PublicRoadJump<'_>, markdown: bool) -> String {
    format!(
        "Road jump: {}% → {}% ({})",
        jump.before_percent,
        jump.after_percent,
        visible(jump.reason, 300, markdown),
    )
}

fn title_and_detail(row: &PublicRow<'_>, markdown: bool) -> String {
    let mut text = visible(row.title, 100, markdown);
    if !row.detail_public.is_empty() {
        text.push_str(" — ");
        text.push_str(&visible(row.detail_public, 300, markdown));
    }
    if row.stale.is_some() {
        text.push_str(" [stale]");
    }
    if let Some(live) = row.live {
        write!(text, " ({live})").expect("write to string");
    }
    text
}

fn visible(text: &str, max_chars: usize, markdown: bool) -> String {
    let mut indices = text.char_indices();
    let truncated = indices.nth(max_chars).is_some();
    let text = if truncated {
        let (end, _) = text
            .char_indices()
            .nth(max_chars - 1)
            .expect("character limit");
        &text[..end]
    } else {
        text
    };
    let mut visible = String::new();
    for ch in text.chars() {
        if ch.is_control() || matches!(ch, '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}') {
            visible.extend(ch.escape_debug());
        } else {
            if markdown && ch.is_ascii_punctuation() {
                visible.push('\\');
            }
            visible.push(ch);
        }
    }
    if truncated {
        visible.push('…');
    }
    visible
}

pub(crate) fn state_word(state: RowState) -> &'static str {
    match state {
        RowState::Open => "open",
        RowState::Running => "running",
        RowState::Done => "done",
    }
}

fn dots(row: &PublicRow<'_>, emoji: bool) -> String {
    let (filled, empty) = match (emoji, row.state) {
        (false, _) => ('●', '○'),
        (true, RowState::Done) => ('🟢', '⚪'),
        (true, _) => ('🟡', '⚪'),
    };
    let steps = usize::from(row.steps.min(10));
    std::iter::repeat_n(filled, steps)
        .chain(std::iter::repeat_n(empty, 10 - steps))
        .collect()
}
