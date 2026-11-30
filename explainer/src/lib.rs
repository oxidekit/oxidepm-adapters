//! Evidence bundles: the only thing a model is ever shown.
//!
//! A bundle holds structured fields only. Every string is either a fixed enum value or a short
//! token from a small character set, and numbers are plain integers. Log text, environment
//! values and paths have no field to land in.

mod build;
mod model;
mod store;

pub use build::{Builder, RawItem};
pub use model::{
    Bundle, Error, Facts, Item, Machine, Severity, Transition, Verdict, Verdicts, MAX_BUNDLE_BYTES,
    MAX_EVIDENCE_IDS, MAX_FACTS, MAX_HISTORY, MAX_ITEMS, MAX_TOKEN, SCHEMA_VERSION,
};
pub use store::BundleStore;
