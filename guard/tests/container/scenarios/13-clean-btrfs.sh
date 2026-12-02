#!/usr/bin/env bash
if [[ ${1:-} != mounted ]]; then
    source /proof/btrfs.sh
    btrfs_fixture 512
    mkdir -p "$mount/lanes/"{clone,nested/foreign,protected,swap} "$mount/keep"
    chown proof:proof "$mount/lanes" "$mount/lanes/"{clone,nested,nested/foreign,protected,swap} "$mount/keep"
    runuser -u proof -- bash "$0" mounted "$mount" &
    check_pid=$!
    # The ledger excludes lanes that already contain a mount. Add one after
    # the plan so the apply step must check the boundary again.
    while [[ ! -e $PROOF_WORK/nested.requested ]]; do
        if ! kill -0 "$check_pid" 2>/dev/null; then
            wait "$check_pid"
            exit 1
        fi
        sleep 0.05
    done
    btrfs_nested_mount "$mount/lanes/nested/foreign"
    printf 'nested mount\n' > "$mount/lanes/nested/foreign/marker"
    chmod a+r "$mount/lanes/nested/foreign/marker"
    touch "$PROOF_WORK/nested.ready"
    status=0
    wait "$check_pid" || status=$?
    check_pid=
    exit "$status"
fi

source /proof/common.sh
source /proof/cleanup-checks.sh
mount=$2
lanes=$mount/lanes
dd if=/dev/urandom of="$mount/keep/original" bs=1M count=32 status=none
sync -f "$mount"
cp --reflink=always "$mount/keep/original" "$lanes/clone/copy"
dd if=/dev/urandom of="$lanes/clone/unique" bs=1M count=4 status=none
printf 'nested output\n' > "$lanes/nested/output"
printf 'protected output\n' > "$lanes/protected/output"
printf 'swapped output\n' > "$lanes/swap/output"
sync -f "$mount"
du_bytes=$(du -s -B1 "$lanes/clone" | cut -f1)
((du_bytes >= 36 * 1024 * 1024)) || fail 'du must include the reflinked extent'
sha256sum "$mount/keep/original" > original.sha256

configure 0 2 <<EOF
[ledger]
tick_seconds = 1
[ledger.clean]
allowed_parents = ["$lanes"]
min_age_days = 0
[ledger.lanes.clone]
roots = ["$lanes/clone"]
[ledger.lanes.nested]
roots = ["$lanes/nested"]
[ledger.lanes.protected]
roots = ["$lanes/protected"]
[ledger.lanes.swap]
roots = ["$lanes/swap"]
EOF
access=$(jq -cn --arg lanes "$lanes" '[$lanes]')
guard_bundle "$access" "$access"
start_daemon
install_guard "$PROOF_WORK/guard.tar.gz"
wait_for 10000 'the cleanup ledger scan' ledger_ready
guard_result 0 ledger lane-state clone=merged nested=merged >/dev/null
plan=$(cleanup_plan clone nested)
approval=$(approve_cleanup "$plan")
touch "$PROOF_WORK/nested.requested"
wait_for 10000 'the nested mount to be installed' test -e "$PROOF_WORK/nested.ready"
result=$(apply_cleanup "$(jq -er .plan_id <<< "$plan")" "$approval")
assert_json 'cleanup must report reclaim and record the skipped mount' "$result" \
    --arg foreign "$lanes/nested/foreign" --argjson du "$du_bytes" '
    .state == "completed" and .report.refused == null
    and any(.report.items[]; .lane == "clone" and .outcome == "removed"
        and .free_before != null and .free_after != null and .freed_bytes != null
        and .freed_bytes == ([0, (.free_after - .free_before)] | max)
        and .freed_bytes < $du / 2)
    and any(.report.items[]; .lane == "nested" and .outcome == "incomplete"
        and .skipped_mounts == [$foreign])
'
jq --argjson du "$du_bytes" '
    .report.items[] | select(.lane == "clone") | {freed_bytes, du_bytes: $du}
' <<< "$result"
[[ ! -e $lanes/clone && ! -e $lanes/nested/output &&
    $(< "$lanes/nested/foreign/marker") == 'nested mount' &&
    $(< "$lanes/protected/output") == 'protected output' &&
    $(< "$lanes/swap/output") == 'swapped output' ]] ||
    fail 'cleanup changed files outside the plan or crossed the nested mount'
sha256sum --check original.sha256

guard_result 0 ledger lane-state clone=active nested=active swap=merged >/dev/null
plan=$(cleanup_plan swap)
approval=$(approve_cleanup "$plan")
mv -- "$lanes/swap" "$lanes/saved"
ln -s -- "$lanes/saved" "$lanes/swap"
result=$(apply_cleanup "$(jq -er .plan_id <<< "$plan")" "$approval")
assert_json 'cleanup must refuse a root replaced with a symlink' "$result" '
    [.report.items[].outcome] == ["refused"]
'
[[ -L $lanes/swap && $(< "$lanes/saved/output") == 'swapped output' ]] ||
    fail 'cleanup changed the symlink or its target'

guard_result 0 ledger lane-state swap=active protected=merged >/dev/null
plan=$(cleanup_plan protected)
approval=$(approve_cleanup "$plan")
{
    printf 'protected_paths = ["%s"]\n' "$lanes/protected"
    cat "$state/config.toml"
} > "$state/config.next"
mv -- "$state/config.next" "$state/config.toml"
result=$(apply_cleanup "$(jq -er .plan_id <<< "$plan")" "$approval")
assert_json 'cleanup must refuse a newly protected path' "$result" --arg path "$lanes/protected" '
    .report.refused == (($path | @json) + " is protected")
    and [.report.items[].outcome] == ["not_attempted"]
'
[[ $(< "$lanes/protected/output") == 'protected output' ]] ||
    fail 'cleanup changed the protected file'
