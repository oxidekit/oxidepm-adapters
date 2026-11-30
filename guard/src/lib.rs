pub mod config;
pub mod state;

use std::collections::BTreeMap;
use std::io;
use std::time::Instant;

/// Monotonic time for evaluating resource rules.
pub trait Clock {
    fn now(&self) -> Instant;
}

/// Resource readings supplied to the rule evaluator.
pub trait Sampler {
    fn sample(&self) -> io::Result<Sample>;
}

#[derive(Debug, Clone, PartialEq)]
pub struct Sample {
    pub load_1m: f64,
    pub ram_available_bytes: u64,
    pub swap_used_bytes: u64,
    /// Free space keyed by the configured mount name.
    pub disk_free_bytes: BTreeMap<String, u64>,
}
