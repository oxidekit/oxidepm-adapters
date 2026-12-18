use std::io;

use serde::Serialize;

// Leave room for the response envelope under the adapter protocol's frame limit.
pub const PAGE_BYTES: usize = 192 * 1024;
pub(crate) const PAGE_ITEMS: usize = 100;

pub fn page<T: Serialize>(values: impl Iterator<Item = T>) -> io::Result<(Vec<T>, bool)> {
    page_by_size(values, PAGE_BYTES, |value| {
        Ok(serde_json::to_vec(value)?.len())
    })
}

pub(crate) fn page_by_size<T>(
    values: impl Iterator<Item = T>,
    byte_limit: usize,
    size: impl Fn(&T) -> io::Result<usize>,
) -> io::Result<(Vec<T>, bool)> {
    let mut page = Vec::new();
    let mut bytes = 0;
    for value in values {
        let item_bytes = size(&value)? + 1;
        if !page.is_empty() && (page.len() == PAGE_ITEMS || bytes + item_bytes > byte_limit) {
            return Ok((page, true));
        }
        bytes += item_bytes;
        page.push(value);
    }
    Ok((page, false))
}
