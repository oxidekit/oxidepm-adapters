use std::path::Path;

use super::usage::Usage;

pub fn balance(mount: &Path, usage: &Usage, unallocated_min_bytes: u64) -> Option<String> {
    if usage.unallocated_bytes >= unallocated_min_bytes
        || usage.data_free_in_allocated_chunks_bytes <= usage.data_total_bytes / 10
    {
        return None;
    }
    let path = mount.to_str()?;
    let argument = if path
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || b"/._-".contains(&byte))
    {
        path.to_owned()
    } else {
        format!("'{}'", path.replace('\'', "'\\''"))
    };
    Some(format!("btrfs balance start -dusage=10 {argument}"))
}
