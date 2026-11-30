//! Own and shared byte accounting on btrfs through the extent map of each file.
//!
//! The extent map ioctl needs only read access to the file. An extent that more than one file
//! or snapshot refers to carries the shared flag. Bytes in unshared extents belong to the file
//! alone; shared extents are counted once per distinct physical address within a lane.

use std::collections::HashSet;
use std::io;
use std::os::fd::{AsRawFd, BorrowedFd, OwnedFd};

const BTRFS_SUPER_MAGIC: i64 = 0x9123_683E;
const FS_IOC_FIEMAP: libc::c_ulong = 0xC020_660B;
const EXTENTS_PER_CALL: usize = 256;

const FLAG_LAST: u32 = 0x0000_0001;
const FLAG_ENCODED: u32 = 0x0000_0008;
const FLAG_SHARED: u32 = 0x0000_2000;

/// Upper limit for remembered shared extents. Past it, repeated extents may count twice.
pub const MAX_TRACKED_EXTENTS: usize = 1 << 22;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Extent {
    logical: u64,
    physical: u64,
    length: u64,
    reserved64: [u64; 2],
    flags: u32,
    reserved: [u32; 3],
}

#[repr(C)]
struct Map {
    start: u64,
    length: u64,
    flags: u32,
    mapped: u32,
    count: u32,
    reserved: u32,
    extents: [Extent; EXTENTS_PER_CALL],
}

/// Whether the file system behind `fd` is btrfs.
pub fn is_btrfs(fd: BorrowedFd<'_>) -> bool {
    let mut stat: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: `stat` is a valid out pointer and `fd` stays open for the call.
    let rc = unsafe { libc::fstatfs(fd.as_raw_fd(), &mut stat) };
    rc == 0 && stat.f_type as i64 == BTRFS_SUPER_MAGIC
}

/// Bytes found in the extents read so far.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Totals {
    pub exclusive: u64,
    pub shared: u64,
    /// An extent was stored encoded (compressed), so its length is the uncompressed size.
    pub encoded: bool,
    /// The set of remembered shared extents was full.
    pub overflow: bool,
}

/// A file whose extent map is being read, a call at a time.
pub struct Cursor {
    fd: OwnedFd,
    next: u64,
}

impl Cursor {
    pub fn new(fd: OwnedFd) -> Self {
        Self { fd, next: 0 }
    }

    /// Read one batch of extents. Returns `true` when the whole file has been read.
    pub fn step(&mut self, seen: &mut HashSet<u64>, totals: &mut Totals) -> io::Result<bool> {
        let mut map = Box::new(Map {
            start: self.next,
            length: u64::MAX - self.next,
            flags: 0,
            mapped: 0,
            count: EXTENTS_PER_CALL as u32,
            reserved: 0,
            extents: [Extent::default(); EXTENTS_PER_CALL],
        });
        // SAFETY: `map` matches the kernel's layout for this request and holds room for the
        // number of extents announced in `count`.
        let rc = unsafe { libc::ioctl(self.fd.as_raw_fd(), FS_IOC_FIEMAP, &mut *map as *mut Map) };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        let mapped = (map.mapped as usize).min(EXTENTS_PER_CALL);
        if mapped == 0 {
            return Ok(true);
        }
        let mut last = false;
        for extent in &map.extents[..mapped] {
            account(extent, seen, totals);
            self.next = extent.logical.saturating_add(extent.length);
            last |= extent.flags & FLAG_LAST != 0;
        }
        Ok(last)
    }
}

fn account(extent: &Extent, seen: &mut HashSet<u64>, totals: &mut Totals) {
    if extent.flags & FLAG_ENCODED != 0 {
        totals.encoded = true;
    }
    if extent.flags & FLAG_SHARED == 0 {
        totals.exclusive = totals.exclusive.saturating_add(extent.length);
    } else if seen.contains(&extent.physical) {
        // Already counted for this lane.
    } else {
        if seen.len() < MAX_TRACKED_EXTENTS {
            seen.insert(extent.physical);
        } else {
            totals.overflow = true;
        }
        totals.shared = totals.shared.saturating_add(extent.length);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn extent(physical: u64, length: u64, flags: u32) -> Extent {
        Extent {
            physical,
            length,
            flags,
            ..Extent::default()
        }
    }

    #[test]
    fn shared_extents_count_once_and_exclusive_extents_always() {
        let (mut seen, mut totals) = (HashSet::new(), Totals::default());
        account(&extent(100, 4096, 0), &mut seen, &mut totals);
        account(&extent(200, 8192, FLAG_SHARED), &mut seen, &mut totals);
        account(&extent(200, 8192, FLAG_SHARED), &mut seen, &mut totals);
        account(&extent(300, 10, FLAG_ENCODED), &mut seen, &mut totals);
        assert_eq!(totals.exclusive, 4106);
        assert_eq!(totals.shared, 8192);
        assert!(totals.encoded);
        assert!(!totals.overflow);
    }

    #[test]
    fn extent_layout_matches_the_kernel_header_sizes() {
        assert_eq!(std::mem::size_of::<Extent>(), 56);
        assert_eq!(std::mem::offset_of!(Map, extents), 32);
    }
}
