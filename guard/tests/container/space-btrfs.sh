#!/usr/bin/env bash
# Compare Guard with btrfs-progs on a throwaway loop-mounted filesystem.
# Run as root in a container with loop devices and mount capability.
# Usage: space-btrfs.sh [image-size-MiB]
set -euo pipefail

if [ "$(id -u)" -ne 0 ]; then
    echo "space-btrfs.sh requires root to set up a loop device" >&2
    exit 1
fi

size_mib="${1:-512}"
here="$(cd "$(dirname "$0")" && pwd)"
crate="$(cd "$here/../.." && pwd)"
work="$(mktemp -d "${WORK_DIR:-${TMPDIR:-/var/tmp}}/guard-space.XXXXXX")"
mnt="$work/mnt"
loop=""

cleanup() {
    status=$?
    if mountpoint -q "$mnt" && ! umount "$mnt"; then
        echo "could not unmount $mnt" >&2
        exit 1
    fi
    if [ -n "$loop" ]; then losetup -d "$loop" || status=1; fi
    rm -rf "$work"
    exit "$status"
}
trap cleanup EXIT

mkdir -p "$mnt" "$work/tmp" "$work/home"
truncate -s "${size_mib}M" "$work/image"
mkfs.btrfs -q --data single --metadata dup "$work/image"
loop="$(losetup --find --show "$work/image")"
mount "$loop" "$mnt"
dd if=/dev/zero of="$mnt/sample" bs=1M count=8 status=none
sync -f "$mnt"

export OXIDEPM_TEST_SPACE_MOUNT="$mnt"
OXIDEPM_TEST_SPACE_UUID="$(blkid -s UUID -o value "$loop")"
export OXIDEPM_TEST_SPACE_UUID
export OXIDEPM_HOME="$work/home" TMPDIR="$work/tmp"
LC_ALL=C btrfs filesystem usage -b "$mnt" > "$work/usage"
cat "$work/usage"
OXIDEPM_TEST_SPACE_EXPECTED="$(python3 - "$work/usage" <<'PY'
import json
import re
import sys
from pathlib import Path

usage = Path(sys.argv[1]).read_text()
patterns = {
    "device_total_bytes": r"Device size:\s*(\d+)",
    "allocated_bytes": r"Device allocated:\s*(\d+)",
    "unallocated_bytes": r"Device unallocated:\s*(\d+)",
    "data_used_bytes": r"Data,single:\s*Size:\s*\d+B?,\s*Used:\s*(\d+)",
    "metadata_used_bytes": r"Metadata,DUP:\s*Size:\s*\d+B?,\s*Used:\s*(\d+)",
}

result = {}
for name, pattern in patterns.items():
    match = re.search(r"^[ \t]*" + pattern, usage, re.MULTILINE | re.IGNORECASE)
    if not match:
        sys.exit(f"btrfs filesystem usage did not report {name}")
    result[name] = int(match.group(1))
print(json.dumps(result))
PY
)"
export OXIDEPM_TEST_SPACE_EXPECTED

cd "$crate"
cargo test --locked --offline --test status_file space_matches_btrfs_filesystem_usage -- --exact --ignored --nocapture
echo "space-btrfs: passed"
