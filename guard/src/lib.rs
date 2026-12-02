pub mod approvals;
pub mod config;
pub mod floors;
pub mod gate;
pub mod holds;
pub mod ledger;
pub mod publish;
pub mod sample;
pub mod slots;
pub mod space;
pub mod state;
pub mod usage;

pub use sample::Sample;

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
