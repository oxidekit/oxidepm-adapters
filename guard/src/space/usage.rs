use std::fs;
use std::io;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::config::valid_filesystem_uuid;

const BTRFS_MAGIC: u64 = 0x9123_683e;
const SECTOR_BYTES: u64 = 512;
const UUID_CHECK_TOLERANCE: u64 = 1 << 20;
const GROUPS: [(&str, u64); 3] = [("data", 1), ("metadata", 4), ("system", 2)];

#[derive(Clone, Copy, Debug)]
pub struct MountStats {
    pub filesystem_type: u64,
    pub total_bytes: u64,
    pub free_bytes: u64,
}

impl MountStats {
    pub fn read(path: &Path) -> io::Result<Self> {
        let stats = rustix::fs::statfs(path)?;
        let block_size = crate::sample::statfs_block_size(&stats)
            .ok_or_else(|| invalid_data("invalid statfs block size"))?;
        let bytes = |blocks: u64| {
            blocks
                .checked_mul(block_size)
                .ok_or_else(|| invalid_data("statfs byte count overflowed"))
        };
        Ok(Self {
            filesystem_type: stats.f_type as u64,
            total_bytes: bytes(stats.f_blocks)?,
            free_bytes: bytes(stats.f_bavail)?,
        })
    }

    pub(super) fn is_btrfs(self) -> bool {
        self.filesystem_type == BTRFS_MAGIC
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Usage {
    pub label: String,
    pub devices: Vec<String>,
    pub df_free_bytes: u64,
    pub device_total_bytes: u64,
    pub allocated_bytes: u64,
    pub unallocated_bytes: u64,
    pub data_total_bytes: u64,
    pub data_used_bytes: u64,
    pub metadata_total_bytes: u64,
    pub metadata_used_bytes: u64,
    pub metadata_free_bytes: u64,
    pub metadata_used_percent: f64,
    pub system_total_bytes: u64,
    pub system_used_bytes: u64,
    pub global_reserve_bytes: u64,
    pub allocation_ratio: f64,
    pub data_free_in_allocated_chunks_bytes: u64,
    pub data_free_explanation: String,
    pub data_profiles: Vec<String>,
    pub metadata_profiles: Vec<String>,
    pub system_profiles: Vec<String>,
    pub uuid_unverified: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum ReadError {
    NotBtrfs,
    Unsupported(String),
    Unavailable(String),
}

impl From<io::Error> for ReadError {
    fn from(error: io::Error) -> Self {
        Self::Unavailable(error.to_string())
    }
}

#[derive(Debug, Serialize)]
pub struct Filesystem {
    pub uuid: String,
    pub label: String,
    pub devices: Vec<String>,
}

pub fn discover(sysfs: &Path) -> io::Result<Vec<Filesystem>> {
    let path = sysfs.join("fs/btrfs");
    let names = match entries(&path, true) {
        Ok(names) => names,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    names
        .into_iter()
        .filter(|name| valid_filesystem_uuid(name))
        .map(|uuid| identity(&path.join(&uuid), uuid))
        .collect()
}

pub fn read(sysfs: &Path, uuid: &str, mount: MountStats) -> Result<Usage, ReadError> {
    if !mount.is_btrfs() {
        return Err(ReadError::NotBtrfs);
    }
    if !valid_filesystem_uuid(uuid) {
        return Err(ReadError::Unavailable("invalid filesystem UUID".to_owned()));
    }
    let uuid = uuid.to_ascii_lowercase();
    let filesystem = sysfs.join("fs/btrfs").join(&uuid);
    let allocation = filesystem.join("allocation");
    for name in entries(&allocation, true)? {
        if name == "mixed" {
            return Err(ReadError::Unsupported(
                "mixed data and metadata block groups".into(),
            ));
        }
        if !GROUPS.iter().any(|(group, _)| name == *group) {
            return Err(ReadError::Unsupported(format!("allocation group {name}")));
        }
    }
    let [data, metadata, system] =
        GROUPS.map(|(name, flags)| Group::read(&allocation.join(name), flags));
    let (data, metadata, system) = (data?, metadata?, system?);
    let allocated_bytes = sum([data.disk_total, metadata.disk_total, system.disk_total])?;
    let logical_bytes = sum([data.total, metadata.total, system.total])?;
    let global_reserve_bytes = integer(&allocation.join("global_rsv_size"))?;

    let Filesystem { label, devices, .. } = identity(&filesystem, uuid)?;
    let device_total_bytes = device_total(sysfs, &filesystem, &devices)?;
    let unallocated_bytes = device_total_bytes
        .checked_sub(allocated_bytes)
        .ok_or_else(|| invalid_data("allocated bytes exceed the device total"))?;
    if metadata.total == 0 || logical_bytes == 0 {
        return Err(invalid_data("metadata allocation is zero").into());
    }
    let uuid_unverified =
        data.profiles.len() != 1 || mount.total_bytes.abs_diff(data.total) > UUID_CHECK_TOLERANCE;

    Ok(Usage {
        label,
        devices,
        df_free_bytes: mount.free_bytes,
        device_total_bytes,
        allocated_bytes,
        unallocated_bytes,
        data_total_bytes: data.total,
        data_used_bytes: data.used,
        metadata_total_bytes: metadata.total,
        metadata_used_bytes: metadata.used,
        metadata_free_bytes: metadata.total - metadata.used,
        metadata_used_percent: 100.0 * (metadata.used as f64 / metadata.total as f64),
        system_total_bytes: system.total,
        system_used_bytes: system.used,
        global_reserve_bytes,
        allocation_ratio: allocated_bytes as f64 / logical_bytes as f64,
        data_free_in_allocated_chunks_bytes: data.total - data.used,
        data_free_explanation:
            "Free bytes inside allocated data chunks are already assigned to data.".into(),
        data_profiles: data.profiles,
        metadata_profiles: metadata.profiles,
        system_profiles: system.profiles,
        uuid_unverified,
    })
}

struct Group {
    total: u64,
    used: u64,
    disk_total: u64,
    profiles: Vec<String>,
}

impl Group {
    fn read(path: &Path, expected_flags: u64) -> Result<Self, ReadError> {
        let flags = integer(&path.join("flags"))?;
        if flags & 5 == 5 {
            return Err(ReadError::Unsupported(
                "mixed data and metadata block groups".into(),
            ));
        }
        if flags != expected_flags {
            return Err(ReadError::Unsupported(format!(
                "unexpected allocation flags in {}",
                path.display()
            )));
        }
        let profiles = entries(path, true)?;
        for profile in &profiles {
            match profile.as_str() {
                "single" | "dup" | "raid0" | "raid1" | "raid10" | "raid1c3" | "raid1c4" => {}
                _ => {
                    return Err(ReadError::Unsupported(format!(
                        "allocation profile {profile}"
                    )))
                }
            }
        }
        let total = integer(&path.join("total_bytes"))?;
        let used = integer(&path.join("bytes_used"))?;
        let disk_total = integer(&path.join("disk_total"))?;
        let disk_used = integer(&path.join("disk_used"))?;
        for counter in ["bytes_may_use", "bytes_reserved", "bytes_readonly"] {
            integer(&path.join(counter))?;
        }
        if used > total || disk_total < total || disk_used > disk_total {
            return Err(
                invalid_data(format!("inconsistent counters in {}", path.display())).into(),
            );
        }
        if total > 0 && profiles.is_empty() {
            return Err(
                invalid_data(format!("no allocation profiles in {}", path.display())).into(),
            );
        }
        Ok(Self {
            total,
            used,
            disk_total,
            profiles,
        })
    }
}

fn identity(path: &Path, uuid: String) -> io::Result<Filesystem> {
    let label = read_file(&path.join("label"))?;
    Ok(Filesystem {
        uuid,
        label: label.strip_suffix('\n').unwrap_or(&label).to_owned(),
        devices: entries(&path.join("devices"), false)?,
    })
}

fn device_total(sysfs: &Path, filesystem: &Path, devices: &[String]) -> Result<u64, ReadError> {
    // A degraded mount can omit the block-device link while retaining its device ID.
    let devinfo = filesystem.join("devinfo");
    let ids = entries(&devinfo, true)?;
    if devices.is_empty() || devices.len() != ids.len() {
        return Err(ReadError::Unsupported(
            "a device has no block-device entry".into(),
        ));
    }
    for id in ids {
        if integer(&devinfo.join(&id).join("missing"))? != 0 {
            return Err(ReadError::Unsupported(format!(
                "btrfs device {id} is missing"
            )));
        }
    }
    let mut total = 0u64;
    for name in devices {
        let path = sysfs.join("class/block").join(name).join("size");
        let sectors = match integer(&path) {
            Ok(0) => {
                return Err(ReadError::Unsupported(format!(
                    "missing device size for {name}"
                )))
            }
            Ok(sectors) => sectors,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Err(ReadError::Unsupported(format!(
                    "missing device size for {name}"
                )));
            }
            Err(error) => return Err(error.into()),
        };
        total = sectors
            .checked_mul(SECTOR_BYTES)
            .and_then(|bytes| total.checked_add(bytes))
            .ok_or_else(|| invalid_data("device size overflowed"))?;
    }
    Ok(total)
}

fn read_file(path: &Path) -> io::Result<String> {
    fs::read_to_string(path).map_err(|error| at_path(path, error))
}

fn integer(path: &Path) -> io::Result<u64> {
    let text = read_file(path)?;
    let digits = text.strip_suffix('\n').unwrap_or(&text);
    if digits.bytes().all(|byte| byte.is_ascii_digit()) {
        if let Ok(value) = digits.parse() {
            return Ok(value);
        }
    }
    Err(invalid_data(format!(
        "expected one unsigned integer in {}",
        path.display()
    )))
}

fn sum(values: [u64; 3]) -> io::Result<u64> {
    values.into_iter().try_fold(0u64, |total, value| {
        total
            .checked_add(value)
            .ok_or_else(|| invalid_data("allocation total overflowed"))
    })
}

fn entries(path: &Path, directories_only: bool) -> io::Result<Vec<String>> {
    let mut names = Vec::new();
    for item in fs::read_dir(path).map_err(|error| at_path(path, error))? {
        let item = item.map_err(|error| at_path(path, error))?;
        if directories_only
            && !item
                .file_type()
                .map_err(|error| at_path(path, error))?
                .is_dir()
        {
            continue;
        }
        names.push(
            item.file_name()
                .into_string()
                .map_err(|_| invalid_data(format!("invalid entry name in {}", path.display())))?,
        );
    }
    names.sort_unstable();
    Ok(names)
}

fn invalid_data(reason: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason.into())
}

fn at_path(path: &Path, error: io::Error) -> io::Error {
    io::Error::new(error.kind(), format!("{}: {error}", path.display()))
}
