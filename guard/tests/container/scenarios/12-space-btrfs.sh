#!/usr/bin/env bash
if [[ ${1:-} != mounted ]]; then
    source /proof/btrfs.sh
    btrfs_fixture 256
    export LC_ALL=C
    limit=$((64 * 1024 * 1024))
    usage() {
        btrfs filesystem usage -b "$mount" > "$PROOF_WORK/usage"
        awk '
            function bytes(value) { sub(/B$/, "", value); return value }
            function used(line) {
                sub(/^.*Used:[[:space:]]*/, "", line)
                sub(/[^0-9].*$/, "", line)
                return line
            }
            /Device size:/ { print "device_total_bytes", bytes($NF) }
            /Device allocated:/ { print "allocated_bytes", bytes($NF) }
            /Device unallocated:/ { print "unallocated_bytes", bytes($NF) }
            /^[[:space:]]*Data,single:/ { print "data_used_bytes", used($0) }
            /^[[:space:]]*Metadata,DUP:/ { print "metadata_used_bytes", used($0) }
        ' "$PROOF_WORK/usage"
    }
    for ((index=1; index<=28; index++)); do
        usage > "$PROOF_WORK/usage.bytes"
        unallocated=$(awk '$1 == "unallocated_bytes" { print $2 }' "$PROOF_WORK/usage.bytes")
        [[ $unallocated =~ ^[0-9]+$ ]]
        if ((unallocated < limit)); then
            break
        fi
        fallocate -l 8M "$mount/fill-$index"
        sync -f "$mount"
    done
    # Free a little data in each group while keeping its chunks allocated.
    for ((file=2; file<index; file+=4)); do
        rm -- "$mount/fill-$file"
    done
    sync -f "$mount"
    usage > "$PROOF_WORK/usage.bytes"
    cat "$PROOF_WORK/usage"
    awk -v limit="$limit" '$1 == "unallocated_bytes" && $2 < limit { low = 1 } END { exit !low }' \
        "$PROOF_WORK/usage.bytes"
    uuid=$(blkid -s UUID -o value "$loop")
    chmod a+r "$PROOF_WORK/usage.bytes"
    runuser -u proof -- bash "$0" mounted "$mount" "$uuid" "$limit"
    usage > "$PROOF_WORK/usage-after.bytes"
    diff -u "$PROOF_WORK/usage.bytes" "$PROOF_WORK/usage-after.bytes"
    exit
fi

source /proof/common.sh
mount=$2 uuid=$3 limit=$4
configure 0 2 <<EOF
[mounts]
fixture = "$mount"
[space.fixture]
mount = "fixture"
uuid = "$uuid"
unallocated_min_bytes = $limit
metadata_used_max_percent = 99
EOF
guard_bundle "$(jq -cn --arg mount "$mount" '[$mount]')" '[]'
start_daemon
install_guard "$PROOF_WORK/guard.tar.gz"
info=$(oxidepm --json adapter info guard)
assert_json 'Guard must lack permission to launch the suggested command' "$info" '
    .grant.spawn.mode == "none" and (.enforced.enforced | index("spawn") != null)
'
wait_for 10000 'the unallocated space alert' public_matches '
    .state == "freeze" and .metrics["btrfs_unallocated_bytes.fixture"].state == "freeze"
'
expected=$(jq -Rn '
    [inputs | split(" ") | {(.[0]): (.[1] | tonumber)}] | add | select(length == 5)
' < "$PROOF_WORK/usage.bytes")
report=$(guard_result 0 space | jq -e .space.fixture)
assert_json 'the five space readings must match btrfs filesystem usage in bytes' "$report" \
    --argjson expected "$expected" '
    .available == true and (. as $report | all($expected | to_entries[]; $report[.key] == .value))
'
text=$(oxidepm guard space)
printf '%s\n' "$text"
[[ $text == *"Suggested command: btrfs balance start -dusage=10 $mount"* ]] ||
    fail 'Guard did not print the balance suggestion'
