//! Shared helpers for optional OxidePM adapters.

pub mod actor;
pub mod approval;
pub mod audit;
pub mod scrub;
pub mod state;

#[cfg(feature = "testing")]
pub mod manifest_check;
