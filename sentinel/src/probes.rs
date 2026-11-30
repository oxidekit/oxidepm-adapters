//! Read Linux host measurements without invoking helper programs.

use std::fs;
use std::io;
use std::path::Path;

pub trait HostProbes {
    fn load_hundredths(&self) -> io::Result<u64>;
    fn swap_percent(&self) -> io::Result<u64>;
    fn available_mib(&self, mount: &Path) -> io::Result<u64>;
}

pub(crate) fn sample_id(kind: &str, now: u64, subject: &str) -> String {
    format!("probe:{kind}:{now}:{subject}")
}

pub struct Linux;

impl HostProbes for Linux {
    fn load_hundredths(&self) -> io::Result<u64> {
        parse_load(&fs::read_to_string("/proc/loadavg")?)
    }

    fn swap_percent(&self) -> io::Result<u64> {
        parse_swap(&fs::read_to_string("/proc/meminfo")?)
    }

    fn available_mib(&self, mount: &Path) -> io::Result<u64> {
        let stat = rustix::fs::statvfs(mount).map_err(io::Error::from)?;
        let block_size = if stat.f_frsize > 0 {
            stat.f_frsize
        } else {
            stat.f_bsize
        };
        if block_size == 0 {
            return Err(invalid("missing filesystem block size"));
        }
        let mib = u128::from(stat.f_bavail) * u128::from(block_size) / (1024 * 1024);
        Ok(mib.try_into().unwrap_or(u64::MAX))
    }
}

pub fn parse_load(contents: &str) -> io::Result<u64> {
    let load: f64 = contents
        .split_ascii_whitespace()
        .next()
        .and_then(|field| field.parse().ok())
        .filter(|value: &f64| value.is_finite() && *value >= 0.0)
        .ok_or_else(|| invalid("invalid one-minute load"))?;
    Ok((load * 100.0).round() as u64)
}

pub fn parse_swap(contents: &str) -> io::Result<u64> {
    fn kib(contents: &str, name: &str) -> io::Result<u64> {
        let mut fields = contents
            .lines()
            .find_map(|line| line.strip_prefix(name))
            .ok_or_else(|| invalid("missing swap measurement"))?
            .split_ascii_whitespace();
        let amount = fields.next().and_then(|field| field.parse().ok());
        match (amount, fields.next(), fields.next()) {
            (Some(amount), Some("kB"), None) => Ok(amount),
            _ => Err(invalid("invalid swap measurement")),
        }
    }

    let total = kib(contents, "SwapTotal:")?;
    let free = kib(contents, "SwapFree:")?;
    let used = total
        .checked_sub(free)
        .ok_or_else(|| invalid("swap free exceeds total"))?;
    if total == 0 {
        return Ok(0);
    }
    Ok((u128::from(used) * 100 / u128::from(total)) as u64)
}

fn invalid(reason: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}
