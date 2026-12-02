#!/usr/bin/env bash
set -euo pipefail
umask 077

btrfs_cleanup() {
    local status=$? index failed=0
    if [[ -n ${check_pid:-} ]]; then
        kill -TERM "$check_pid" 2>/dev/null || :
        wait "$check_pid" || :
    fi
    for ((index=${#mounts[@]}-1; index>=0; index--)); do
        if mountpoint -q -- "${mounts[index]}"; then
            umount -- "${mounts[index]}" || failed=1
        fi
    done
    if [[ -n $loop ]]; then
        losetup -d "$loop" || failed=1
    fi
    if ((failed)); then
        status=1
    else
        rm -rf -- "$fixture" || status=1
    fi
    exit "$status"
}

btrfs_fixture() {
    local size=$1 candidate device
    if [[ ! $size =~ ^[1-9][0-9]{0,3}$ ]] || ((size > 2048)); then
        echo 'The btrfs fixture size must be between 1 and 2048 MiB.' >&2
        return 1
    fi
    fixture=$(mktemp -d "/proof-work/${PROOF_WORK##*/}.XXXXXXXX")
    image=$fixture/image
    mount=$fixture/mnt
    loop=
    mounts=("$mount")
    trap btrfs_cleanup EXIT
    trap 'exit 130' INT
    trap 'exit 143' TERM
    chmod 0711 "$fixture"
    mkdir "$mount"
    truncate -s "${size}M" "$image"
    mkfs.btrfs -q --data single --metadata dup "$image"
    candidate=$(losetup --find)
    if [[ ! -b $candidate ]]; then
        # The kernel can allocate a new loop after Docker populated /dev.
        device=$(< "/sys/class/block/${candidate##*/}/dev")
        mknod "$candidate" b "${device%:*}" "${device#*:}"
    fi
    loop=$(losetup --find --show "$image")
    printf '%s %s\n' "$loop" "$image" >> /proof-work/loops
    mount -t btrfs -o nodiscard "$loop" "$mount"
    chown proof:proof "$mount"
}

btrfs_nested_mount() {
    local target=$1
    mounts+=("$target")
    mount -t tmpfs -o size=1m,mode=0755 tmpfs "$target"
}
