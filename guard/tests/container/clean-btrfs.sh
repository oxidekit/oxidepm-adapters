#!/usr/bin/env bash
# Exercise Guard cleanup on a throwaway btrfs loop image.
# Run as root in a container with loop devices and mount capability.
# Usage: clean-btrfs.sh [image-size-MiB]
set -euo pipefail

if [ "$(id -u)" -ne 0 ]; then
    echo "clean-btrfs.sh requires root to set up a loop device" >&2
    exit 1
fi

size_mib="${1:-512}"
if [[ ! "$size_mib" =~ ^[1-9][0-9]*$ ]]; then
    echo "image size must be a positive number of MiB" >&2
    exit 1
fi
here="$(cd "$(dirname "$0")" && pwd)"
crate="$(cd "$here/../.." && pwd)"
work="$(mktemp -d -- "${WORK_DIR:-${TMPDIR:-/var/tmp}}/guard-clean.XXXXXX")"
work="$(cd "$work" && pwd)"
mnt="$work/mnt"
loop=""

cleanup() {
    status=$?
    if mountpoint -q "$mnt" && ! umount -- "$mnt"; then
        echo "could not unmount $mnt" >&2
        exit 1
    fi
    if [ -n "$loop" ]; then losetup -d "$loop" || status=1; fi
    rm -rf -- "$work"
    exit "$status"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

mkdir -p "$mnt" "$work/home"
truncate -s "${size_mib}M" "$work/image"
mkfs.btrfs -q --data single --metadata dup "$work/image"
loop="$(losetup --find --show "$work/image")"
mount -t btrfs "$loop" "$mnt"
mkdir "$mnt/tmp"

export OXIDEPM_HOME="$work/home"
export TMPDIR="$mnt/tmp"
export OXIDEPM_TEST_CLEAN_BTRFS_ROOT="$mnt/tmp"
cd "$crate"

status=0
run_check() {
    local test="$1" label="$2"
    if cargo test --locked --offline --test clean_engine "$test" -- --exact --ignored --nocapture; then
        echo "PASS $label"
    else
        echo "FAIL $label"
        status=1
    fi
}

run_check cleanup_reflink_reclaims_less_than_the_disk_usage "reflink space accounting"
run_check cleanup_keeps_a_nested_mount "nested mount boundary"
run_check cleanup_refuses_a_bind_mount_of_protected_content "protected directory identity"
exit "$status"
