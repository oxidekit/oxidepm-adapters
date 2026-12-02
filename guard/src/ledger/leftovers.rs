use chrono::{DateTime, Utc};
use serde::Serialize;

use super::cache::{Accuracy, Reach};
use super::lane_states::{LaneState, LaneStates};
use super::{LaneReport, Report};

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct ReclaimRow<'a> {
    pub lane: &'a str,
    pub state: &'static str,
    pub age_days: Option<i64>,
    pub allocated_bytes: u64,
    pub own_bytes: Option<u64>,
    pub accuracy: Option<Accuracy>,
    pub reclaimable_bytes: u64,
    pub protected: bool,
    pub protected_hits: &'a [String],
    pub reason: &'static str,
}

impl<'a> ReclaimRow<'a> {
    fn new(
        name: &'a str,
        lane: &'a LaneReport,
        state: Option<LaneState>,
        min_age_days: u32,
        now: DateTime<Utc>,
    ) -> Self {
        let figure = lane.figure.as_ref();
        let age_days = figure
            .and_then(|figure| figure.newest_modified)
            .map(|modified| (now - modified).num_days().max(0));
        let protected_hits = figure.map_or(&[][..], |figure| figure.protected_hits.as_slice());
        let allocated_bytes = figure.map_or(0, |figure| figure.allocated_bytes);
        let own_bytes = figure.and_then(|figure| figure.own_bytes);
        let (reclaimable_bytes, reason) = if !protected_hits.is_empty() {
            (0, "protected")
        } else if lane.scanning || figure.is_none() {
            (0, "scanning")
        } else if figure.is_some_and(|figure| {
            figure.reach != Reach::Ok
                || figure.unreadable_entries != 0
                || figure.skipped_mounts != 0
        }) {
            (0, "unreachable")
        } else if lane.contains_lane {
            (0, "contains a configured lane")
        } else if !lane.orphan && matches!(state, None | Some(LaneState::Active)) {
            (0, "state")
        } else if (lane.orphan || state == Some(LaneState::Finished))
            && age_days.is_none_or(|days| days < i64::from(min_age_days))
        {
            (0, "age")
        } else {
            (own_bytes.unwrap_or(allocated_bytes), "eligible")
        };
        Self {
            lane: name,
            state: if lane.orphan {
                "orphan"
            } else {
                state.map_or("unknown", LaneState::as_str)
            },
            age_days,
            allocated_bytes,
            own_bytes,
            accuracy: figure.map(|figure| figure.accuracy),
            reclaimable_bytes,
            protected: !protected_hits.is_empty(),
            protected_hits,
            reason,
        }
    }
}

pub fn rows<'a>(
    report: &'a Report,
    states: &LaneStates,
    min_age_days: u32,
    now: DateTime<Utc>,
) -> Vec<ReclaimRow<'a>> {
    let mut rows: Vec<_> = report
        .lanes
        .iter()
        .map(|(name, lane)| {
            let state = states.lanes.get(name).map(|record| record.state);
            ReclaimRow::new(name, lane, state, min_age_days, now)
        })
        .collect();
    rows.sort_by(|a, b| {
        b.reclaimable_bytes
            .cmp(&a.reclaimable_bytes)
            .then_with(|| b.age_days.cmp(&a.age_days))
            .then_with(|| a.lane.cmp(b.lane))
    });
    rows
}

impl crate::config::LedgerConfig {
    pub(crate) fn reclaim_age_days(&self) -> u32 {
        self.leftovers.min_age_days
    }
}

impl Report {
    pub(super) fn reclaim_rows<'a>(
        &'a self,
        states: &LaneStates,
        ledger: &crate::config::LedgerConfig,
        now: DateTime<Utc>,
    ) -> Vec<ReclaimRow<'a>> {
        rows(self, states, ledger.reclaim_age_days(), now)
    }
}

impl crate::config::LedgerConfig {
    pub(super) fn reclaim_minimum_days(&self, state: super::plan::CleanState) -> u32 {
        match state {
            super::plan::CleanState::Orphan | super::plan::CleanState::Finished => {
                self.reclaim_age_days()
            }
            _ => 0,
        }
    }
}
