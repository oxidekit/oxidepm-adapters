mod canary_files;
pub mod config;
pub mod confine;
mod diffscan;
mod git;
mod git_objects;
pub mod repo;

pub(crate) fn error_kind(kind: std::io::ErrorKind) -> &'static str {
    use std::io::ErrorKind::*;
    match kind {
        NotFound => "not found",
        PermissionDenied => "permission denied",
        InvalidData | InvalidInput => "invalid data",
        Unsupported => "unsupported",
        NotADirectory => "not a directory",
        _ => "read error",
    }
}

pub(crate) fn check_running(stopping: &std::sync::atomic::AtomicBool) -> std::io::Result<()> {
    if stopping.load(std::sync::atomic::Ordering::Acquire) {
        Err(std::io::ErrorKind::Interrupted.into())
    } else {
        Ok(())
    }
}
