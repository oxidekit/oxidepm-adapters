//! The daily budget and the monthly money cap. Every call is reserved before it is made, under a
//! file lock, so two processes cannot overshoot the caps together.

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
/// Tokens added to the worst case for the message framing around the request text.
const FRAMING_TOKENS: u64 = 64;

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct State {
    /// UTC day, `YYYY-MM-DD`.
    pub day: String,
    pub calls: u64,
    pub tokens: u64,
    /// Time of the last call per item key, in milliseconds.
    pub per_item: BTreeMap<String, u64>,
    /// Money reserved or spent on remote calls in `month`, in millionths of a US dollar.
    #[serde(default)]
    pub micro_usd: u64,
    /// UTC month, `YYYY-MM`. Empty in files written before the money cap existed.
    #[serde(default)]
    pub month: String,
}

impl State {
    /// Move the counters to the time `now_ms`: a new UTC day clears the day's counters, a new
    /// UTC month clears the money spent.
    fn roll(&mut self, now_ms: u64) {
        let day = utc_day(now_ms);
        if self.day != day {
            self.day = day;
            self.calls = 0;
            self.tokens = 0;
            self.per_item.clear();
        }
        let month = utc_month(now_ms);
        if self.month != month {
            self.month = month;
            self.micro_usd = 0;
        }
    }
}

/// Prices of a remote model, in millionths of a US dollar per million tokens.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Price {
    pub in_per_mtok: u64,
    pub out_per_mtok: u64,
}

impl Price {
    /// The cost of a call in millionths of a US dollar, rounded up.
    pub fn cost(&self, tokens_in: u64, tokens_out: u64) -> u64 {
        // Each product fits in u128; only their sum at the extremes needs to saturate.
        let total = (u128::from(tokens_in) * u128::from(self.in_per_mtok))
            .saturating_add(u128::from(tokens_out) * u128::from(self.out_per_mtok));
        u64::try_from(total.div_ceil(1_000_000)).unwrap_or(u64::MAX)
    }
}

/// What a remote call may cost: its prices and the most it can cost.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cost {
    pub price: Price,
    pub worst_micro_usd: u64,
}

/// The most input tokens a request of this many bytes can use: one per byte, plus framing.
pub fn worst_case_input_tokens(request_bytes: usize) -> u64 {
    (request_bytes as u64).saturating_add(FRAMING_TOKENS)
}

/// Why a call was not allowed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Denied {
    CallsExhausted,
    TokensExhausted,
    /// The month's money cap for remote calls would be passed.
    SpendCap,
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
            Self::SpendCap => "spend_cap",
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
            Self::SpendCap => {
                f.write_str("the monthly spending cap for remote calls would be passed")
            }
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
    month: String,
    /// The money reserved, and the prices to settle it with. `None` for a local call.
    money: Option<(u64, Price)>,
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

/// The UTC month of a time in milliseconds, as `YYYY-MM`.
pub fn utc_month(now_ms: u64) -> String {
    let mut day = utc_day(now_ms);
    day.truncate(7);
    day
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
        state.roll(now_ms);
        Ok(state)
    }

    /// Count one call and its estimated tokens now, before the call is made. A new UTC day
    /// starts from zero. The same item key is held back for the cooldown.
    pub fn reserve(&self, now_ms: u64, item: &str, estimate: u64) -> Result<Reservation, Denied> {
        self.reserve_with(now_ms, item, estimate, None, true)
    }

    /// Like `reserve`, for the one retry of a call that returned unusable text: the daily
    /// caps still apply, the item cooldown does not.
    pub fn reserve_retry(
        &self,
        now_ms: u64,
        item: &str,
        estimate: u64,
    ) -> Result<Reservation, Denied> {
        self.reserve_with(now_ms, item, estimate, None, false)
    }

    /// Like `reserve`, for a call that costs money: the worst case is also counted against the
    /// month's cap, and a cap of zero refuses the call.
    pub fn reserve_paid(
        &self,
        now_ms: u64,
        item: &str,
        estimate: u64,
        cost: Cost,
    ) -> Result<Reservation, Denied> {
        self.reserve_with(now_ms, item, estimate, Some(cost), true)
    }

    /// Like `reserve_retry`, for a call that costs money.
    pub fn reserve_paid_retry(
        &self,
        now_ms: u64,
        item: &str,
        estimate: u64,
        cost: Cost,
    ) -> Result<Reservation, Denied> {
        self.reserve_with(now_ms, item, estimate, Some(cost), false)
    }

    fn reserve_with(
        &self,
        now_ms: u64,
        item: &str,
        estimate: u64,
        cost: Option<Cost>,
        cooldown: bool,
    ) -> Result<Reservation, Denied> {
        let _lock = Lock::exclusive(&self.dir.join(LOCK_FILE)).map_err(|_| Denied::Unavailable)?;
        let mut state = self.load().map_err(|_| Denied::Unavailable)?;
        state.roll(now_ms);
        if state.calls >= u64::from(self.limits.daily_calls) {
            return Err(Denied::CallsExhausted);
        }
        if state.tokens.saturating_add(estimate) > self.limits.daily_tokens {
            return Err(Denied::TokensExhausted);
        }
        if let Some(cost) = cost {
            let total = state.micro_usd.saturating_add(cost.worst_micro_usd);
            if self.limits.monthly_micro_usd == 0 || total > self.limits.monthly_micro_usd {
                return Err(Denied::SpendCap);
            }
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
        if let Some(cost) = cost {
            state.micro_usd = state.micro_usd.saturating_add(cost.worst_micro_usd);
        }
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
        Ok(Reservation {
            day: state.day,
            estimate,
            month: state.month,
            money: cost.map(|cost| (cost.worst_micro_usd, cost.price)),
        })
    }

    /// Replace the estimate, and the money reserved, with the reported usage. Without a report
    /// the reservation stays, so the count never goes below what was reserved. Tokens settle
    /// only within the same UTC day, money only within the same UTC month.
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
        if state.day == reservation.day {
            state.tokens = state
                .tokens
                .saturating_sub(reservation.estimate)
                .saturating_add(tin.saturating_add(tout));
        }
        if let Some((reserved, price)) = reservation.money {
            if state.month == reservation.month {
                state.micro_usd = state
                    .micro_usd
                    .saturating_sub(reserved)
                    .saturating_add(price.cost(tin, tout));
            }
        }
        let _ = self.store(&state);
    }
}
