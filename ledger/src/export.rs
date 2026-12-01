//! The public projection of a ledger.

use serde::Serialize;

use crate::evidence::{Evidence, EvidenceKind, EvidenceLink};
use crate::stale::DAY_MS;
use crate::{Ledger, Row, RowState};

#[derive(Serialize)]
pub struct PublicExport<'a> {
    schema_version: u8,
    name: &'a str,
    generated_at: u64,
    road_version: u32,
    percent: u8,
    finished_rows: u64,
    road_jump: Option<PublicRoadJump<'a>>,
    rows: Vec<PublicRow<'a>>,
    next_after: Option<&'a str>,
}

#[derive(Serialize)]
pub struct PublicRow<'a> {
    id: &'a str,
    title: &'a str,
    group: &'a str,
    stage: &'a str,
    state: RowState,
    steps: u8,
    weight: u32,
    depends_on: &'a [String],
    detail_public: &'a str,
    stale: Option<PublicStale>,
    evidence: Vec<PublicEvidence<'a>>,
    live: Option<()>,
}

#[derive(Clone, Copy, Serialize)]
struct PublicRoadJump<'a> {
    before_percent: u8,
    after_percent: u8,
    reason: &'a str,
    at: u64,
}

#[derive(Serialize)]
struct PublicStale {
    since_days: u64,
    after_days: u32,
}

#[derive(Serialize)]
struct PublicEvidence<'a> {
    kind: EvidenceKind,
    #[serde(rename = "ref")]
    reference: Option<&'a str>,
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
                depends_on,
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

fn public_evidence(link: &EvidenceLink) -> PublicEvidence<'_> {
    let reference = link.reference.as_str();
    let public_ref = matches!(link.kind, EvidenceKind::Commit | EvidenceKind::Decision)
        && (1..=64).contains(&reference.len())
        && reference
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._:-".contains(&byte));
    PublicEvidence {
        kind: link.kind,
        reference: public_ref.then_some(reference),
    }
}
