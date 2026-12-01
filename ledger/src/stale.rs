use std::io;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;

use crate::row::check_id;
use crate::{Row, Store};

pub const DEFAULT_STALE_AFTER_DAYS: u32 = 7;
pub(crate) const DAY_MS: u64 = 86_400_000;
const PAGE_SIZE: usize = 100;

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct StaleRow {
    pub ledger: String,
    pub id: String,
    pub last_moved: u64,
    pub stale_after_days: u32,
}

pub fn now_ms() -> u64 {
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
}

pub(crate) fn moved(before: Option<&Row>, after: Option<&Row>) -> bool {
    before
        .zip(after)
        .is_some_and(|(before, after)| before.steps != after.steps || before.state != after.state)
}

pub(crate) fn is_stale(now: u64, last_moved: u64, days: u32) -> bool {
    now.saturating_sub(last_moved) >= u64::from(days) * DAY_MS
}

#[derive(Serialize)]
pub struct StalePage {
    pub rows: Vec<StaleRow>,
    pub next_after: Option<String>,
}

impl StaleRow {
    pub fn cursor(&self) -> String {
        format!("{}/{}", self.ledger, self.id)
    }
}

pub fn list(
    state: &Path,
    name: Option<&str>,
    after: Option<&str>,
    now: u64,
) -> io::Result<StalePage> {
    let (after_name, after_id) = if let Some(after) = after {
        let (ledger, id) = after.split_once('/').ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "--after requires LEDGER/ROW")
        })?;
        check_id(ledger)?;
        check_id(id)?;
        (ledger, id)
    } else {
        ("", "")
    };
    let names = if let Some(name) = name {
        check_id(name)?;
        if after.is_some() && after_name != name {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "--after must name the selected ledger",
            ));
        }
        vec![name.to_owned()]
    } else {
        Store::names(state)?
    };
    let mut rows = Vec::new();
    for name in names.iter().filter(|name| name.as_str() >= after_name) {
        let ledger = Store::open(state, name)?.read()?;
        for row in ledger.snapshot.rows.values() {
            if (name.as_str(), row.id.as_str()) <= (after_name, after_id) {
                continue;
            }
            let Some(item) = ledger.stale_row(name, row, now) else {
                continue;
            };
            if rows.len() == PAGE_SIZE {
                let next_after = rows.last().map(StaleRow::cursor);
                return Ok(StalePage { rows, next_after });
            }
            rows.push(item);
        }
    }
    Ok(StalePage {
        rows,
        next_after: None,
    })
}
