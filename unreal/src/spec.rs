//! Bounded project files and arguments for Unreal's spec-driven commands.

use std::fs::OpenOptions;
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use serde::de::DeserializeOwned;

use crate::run::{canonical_inside, Refused};

const MAX_BYTES: u64 = 64 * 1024;

pub fn read<T: DeserializeOwned>(cwd: &Path, path: &str) -> Result<(T, String), Refused> {
    let path = canonical_inside(cwd, Path::new(path), "spec")?;
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|e| Refused(format!("spec: {e}")))?;
    if !file
        .metadata()
        .map_err(|e| Refused(format!("spec: {e}")))?
        .is_file()
    {
        return Err(Refused("the spec must be a regular file".into()));
    }
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| Refused(format!("spec: {e}")))?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(Refused("the spec can have at most 64 KiB".into()));
    }
    let text = String::from_utf8(bytes).map_err(|_| Refused("the spec must be UTF-8".into()))?;
    let spec = toml::from_str(&text).map_err(toml_error)?;
    Ok((spec, text))
}

pub fn toml_error(error: toml::de::Error) -> Refused {
    Refused(format!("invalid spec: {}", error.message()))
}

pub fn check_extra(args: &[String]) -> Result<(), Refused> {
    for arg in args {
        let option = arg
            .trim_start_matches('-')
            .split('=')
            .next()
            .unwrap_or_default();
        if arg.starts_with('-')
            && ["project", "run", "log", "abslog"]
                .iter()
                .any(|reserved| option.eq_ignore_ascii_case(reserved))
        {
            return Err(Refused(format!("argv cannot override -{option}")));
        }
    }
    Ok(())
}
