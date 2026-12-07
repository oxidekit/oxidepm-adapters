//! Bounded parsers and snapshot comparison for read-only repository observations.
#![forbid(unsafe_code)]

mod advertisement;
mod guard;
mod observer;

pub use advertisement::{
    parse_advertisement, ParseError, RefValue, Snapshot, MAX_ADVERTISEMENT_BYTES, MAX_REFS,
};
pub use guard::{check_push_guard, GuardReport, PushGuard};
pub use observer::{Change, Finding, Observation, Observer, Status};

mod bundle;
mod ci;
mod commands;
mod config;
mod frozen;
mod git;
mod glob;
mod size;

pub use bundle::BundleOutcome;
pub use ci::{CiError, CiOutcome};
pub use commands::RepoCommands;

pub use glob::glob_matches;
