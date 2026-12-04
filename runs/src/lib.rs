//! Runs work under caps and keeps an append-only run record.

pub mod campaign;
pub mod caps;
pub mod exec;
mod files;
pub mod flaky;
mod fresh;
pub mod line_judge;
pub mod proof;
pub mod record;
mod release;
mod result_json;
pub mod skeleton;
mod soak;
pub mod spec;
pub mod summary;
pub mod timing;
pub mod verbs;

use std::sync::atomic::AtomicBool;

/// Set when the adapter is stopping: running programs are ended by group.
pub static STOPPING: AtomicBool = AtomicBool::new(false);
