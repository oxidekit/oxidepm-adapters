use crate::sample::{MetricValue, Reading, Sample};

use super::usage::Usage;

pub(crate) fn names(name: &str) -> [String; 2] {
    [
        format!("btrfs_unallocated_bytes.{name}"),
        format!("btrfs_metadata_used_percent.{name}"),
    ]
}

pub fn record(sample: &mut Sample, name: &str, usage: &Usage) {
    let [unallocated, metadata] = names(name);
    sample.insert(
        unallocated,
        Reading::Value(MetricValue::Bytes(usage.unallocated_bytes)),
    );
    sample.insert(
        metadata,
        Reading::Value(MetricValue::Scalar(usage.metadata_used_percent)),
    );
}
