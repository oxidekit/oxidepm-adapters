//! The daily budget. Every call is reserved before it is made, under a file lock, so two
//! processes cannot overshoot the caps together.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::config::Budget as Limits;
use crate::fsutil::{ensure_dir, read_capped, write_private, Lock};
use crate::model::Error;

const STATE_FILE: &str = "budget.json";
const LOCK_FILE: &str = "budget.lock";
const MAX_STATE_BYTES: u64 = 256 * 1024;
/// Most per-item times kept; the oldest go first.
const MAX_ITEMS_KEPT: usize = 1024;
const DAY_MS: u64 = 86_400_000;

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct State {
    /// UTC day, `YYYY-MM-DD`.
    pub day: String,
    pub calls: u64,
    pub tokens: u64,
    /// Time of the last call per item key, in milliseconds.
    pub per_item: BTreeMap<String, u64>,
}

/// Why a call was not allowed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Denied {
    CallsExhausted,
    TokensExhausted,
    /// Seconds left before the same item may be explained again.
    Cooldown(u64),
    /// The budget file could not be read or written; no call is made.
    Unavailable,
}

impl Denied {
    pub fn label(&self) -> &'static str {
        match self {
            Self::CallsExhausted => "calls_exhausted",
            Self::TokensExhausted => "tokens_exhausted",
            Self::Cooldown(_) => "cooldown",
            Self::Unavailable => "budget_unavailable",
        }
    }
}

impl fmt::Display for Denied {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CallsExhausted => f.write_str("the daily call budget is used up"),
            Self::TokensExhausted => f.write_str("the daily token budget is used up"),
            Self::Cooldown(secs) => write!(f, "this item was explained recently; try in {secs} s"),
            Self::Unavailable => f.write_str("the budget could not be checked"),
        }
    }
}

impl std::error::Error for Denied {}

/// A call that was counted before it was made.
#[derive(Debug, PartialEq, Eq)]
pub struct Reservation {
    day: String,
    estimate: u64,
}

impl Reservation {
    pub fn estimate(&self) -> u64 {
        self.estimate
    }
}

/// Tokens to reserve for a call: the user message length over three, plus the output limit.
pub fn estimate_tokens(user_chars: usize, max_output_tokens: u32) -> u64 {
    user_chars as u64 / 3 + u64::from(max_output_tokens)
}

/// The UTC day of a time in milliseconds, as `YYYY-MM-DD`.
pub fn utc_day(now_ms: u64) -> String {
    let z = (now_ms / DAY_MS) as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}")
}

pub struct Budget {
    dir: PathBuf,
    limits: Limits,
}

impl Budget {
    pub fn open(state: &Path, limits: Limits) -> Result<Self, Error> {
        ensure_dir(state)?;
        Ok(Self {
            dir: state.to_path_buf(),
            limits,
        })
    }

    fn load(&self) -> Result<State, Error> {
        match read_capped(&self.dir.join(STATE_FILE), MAX_STATE_BYTES)? {
            None => Ok(State::default()),
            Some(bytes) => serde_json::from_slice(&bytes)
                .map_err(|_| Error::Invalid("budget file is not valid".to_owned())),
        }
    }

    fn store(&self, state: &State) -> Result<(), Error> {
        let bytes = serde_json::to_vec(state).expect("budget state serializes");
        write_private(&self.dir.join(STATE_FILE), &bytes)
    }

    /// The counters for the day of `now_ms`, without changing anything.
    pub fn usage(&self, now_ms: u64) -> Result<State, Error> {
        let _lock = Lock::exclusive(&self.dir.join(LOCK_FILE))?;
        let mut state = self.load()?;
        if state.day != utc_day(now_ms) {
            state = State {
                day: utc_day(now_ms),
                ..State::default()
            };
        }
        Ok(state)
    }

    /// Count one call and its estimated tokens now, before the call is made. A new UTC day
    /// starts from zero. The same item key is held back for the cooldown.
    pub fn reserve(&self, now_ms: u64, item: &str, estimate: u64) -> Result<Reservation, Denied> {
        self.reserve_with(now_ms, item, estimate, true)
    }

    /// Like `reserve`, for the one retry of a call that returned unusable text: the daily
    /// caps still apply, the item cooldown does not.
    pub fn reserve_retry(
        &self,
        now_ms: u64,
        item: &str,
        estimate: u64,
    ) -> Result<Reservation, Denied> {
        self.reserve_with(now_ms, item, estimate, false)
    }

    fn reserve_with(
        &self,
        now_ms: u64,
        item: &str,
        estimate: u64,
        cooldown: bool,
    ) -> Result<Reservation, Denied> {
        let _lock = Lock::exclusive(&self.dir.join(LOCK_FILE)).map_err(|_| Denied::Unavailable)?;
        let mut state = self.load().map_err(|_| Denied::Unavailable)?;
        let day = utc_day(now_ms);
        if state.day != day {
            state = State {
                day: day.clone(),
                ..State::default()
            };
        }
        if state.calls >= u64::from(self.limits.daily_calls) {
            return Err(Denied::CallsExhausted);
        }
        if state.tokens.saturating_add(estimate) > self.limits.daily_tokens {
            return Err(Denied::TokensExhausted);
        }
        if cooldown {
            let wait_ms = self.limits.per_item_cooldown_secs.saturating_mul(1000);
            if let Some(last) = state.per_item.get(item) {
                let ready = last.saturating_add(wait_ms);
                if now_ms < ready {
                    return Err(Denied::Cooldown((ready - now_ms).div_ceil(1000)));
                }
            }
        }
        state.calls += 1;
        state.tokens = state.tokens.saturating_add(estimate);
        state.per_item.insert(item.to_owned(), now_ms);
        while state.per_item.len() > MAX_ITEMS_KEPT {
            let oldest = state
                .per_item
                .iter()
                .min_by_key(|(_, at)| **at)
                .map(|(key, _)| key.clone())
                .expect("the map is not empty");
            state.per_item.remove(&oldest);
        }
        self.store(&state).map_err(|_| Denied::Unavailable)?;
        Ok(Reservation { day, estimate })
    }

    /// Replace the estimate with the reported usage. Without a report the estimate stays, so
    /// the count never goes below what was reserved.
    pub fn settle(
        &self,
        reservation: Reservation,
        tokens_in: Option<u64>,
        tokens_out: Option<u64>,
    ) {
        let (Some(tin), Some(tout)) = (tokens_in, tokens_out) else {
            return;
        };
        let Ok(_lock) = Lock::exclusive(&self.dir.join(LOCK_FILE)) else {
            return;
        };
        let Ok(mut state) = self.load() else { return };
        if state.day != reservation.day {
            return;
        }
        state.tokens = state
            .tokens
            .saturating_sub(reservation.estimate)
            .saturating_add(tin.saturating_add(tout));
        let _ = self.store(&state);
    }
}
