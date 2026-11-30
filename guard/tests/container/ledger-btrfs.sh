#!/usr/bin/env bash
# Run the Guard ledger tests on a throwaway btrfs loop image.
#
# Needs root (or a privileged container) with losetup, mkfs.btrfs and mount.
# Usage: ledger-btrfs.sh [image-size-MiB]
set -euo pipefail

size_mib="${1:-256}"
here="$(cd "$(dirname "$0")" && pwd)"
crate="$(cd "$here/../.." && pwd)"
work="$(mktemp -d "${WORK_DIR:-/var/tmp}/guard-ledger.XXXXXX")"
mnt="$work/mnt"
loop=""

cleanup() {
    status=$?
    if mountpoint -q "$mnt" 2>/dev/null; then umount "$mnt" || true; fi
    if [ -n "$loop" ]; then losetup -d "$loop" || true; fi
    rm -rf "$work"
    exit "$status"
}
trap cleanup EXIT

mkdir -p "$mnt"
truncate -s "${size_mib}M" "$work/image"
mkfs.btrfs -q "$work/image"
loop="$(losetup --find --show "$work/image")"
mount "$loop" "$mnt"
mkdir "$mnt/tmp" "$mnt/fixture"

# A fixture with one reflinked pair and one unrelated file, each 4 MiB.
head -c 4194304 /dev/urandom > "$mnt/fixture/original"
head -c 4194304 /dev/urandom > "$mnt/fixture/unrelated"
sync
cp --reflink=always "$mnt/fixture/original" "$mnt/fixture/copy"
sync
echo "btrfs filesystem du for the fixture, for comparison:"
btrfs filesystem du -s --raw "$mnt/fixture"

# The ledger tests create their trees below TMPDIR, which is now on btrfs.
export TMPDIR="$mnt/tmp"
cd "$crate"
cargo test --offline --test ledger_scan -- --nocapture
echo "ledger-btrfs: passed"
