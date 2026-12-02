#!/usr/bin/env bash
if [[ ${1:-} != mounted ]]; then
    source /proof/btrfs.sh
    btrfs_fixture 256
    mkdir "$mount/ledger"
    dd if=/dev/urandom of="$mount/ledger/original" bs=1M count=4 status=none
    dd if=/dev/urandom of="$mount/ledger/unrelated" bs=1M count=4 status=none
    sync -f "$mount"
    cp --reflink=always "$mount/ledger/original" "$mount/ledger/copy"
    sync -f "$mount"
    LC_ALL=C btrfs filesystem du --summarize --raw "$mount/ledger" > "$PROOF_WORK/du"
    chmod -R a+rX "$mount/ledger"
    chmod a+r "$PROOF_WORK/du"
    runuser -u proof -- bash "$0" mounted "$mount"
    exit
fi

source /proof/common.sh
source /proof/cleanup-checks.sh
root=$2/ledger
configure 0 2 <<EOF
[ledger]
tick_seconds = 1
[ledger.lanes.fixture]
roots = ["$root"]
EOF
guard_bundle "$(jq -cn --arg root "$root" '[$root]')" '[]'
start_daemon
install_guard "$PROOF_WORK/guard.tar.gz"
wait_for 10000 'the btrfs ledger scan' ledger_ready
figure=$(guard_result 0 ledger | jq -e .lanes.fixture.figure)
assert_json 'the reflink must share one copy of its extents' "$figure" '
    .reach == "ok" and .accuracy == "exact" and .files == 3
    and .apparent_bytes == 12582912 and .own_bytes == 4194304 and .shared_bytes == 4194304
'

cat "$PROOF_WORK/du"
read -r total own shared _ < <(sed -n '2p' "$PROOF_WORK/du")
[[ $total == 12582912 && $own =~ ^[0-9]+$ && $shared =~ ^[0-9]+$ ]] ||
    fail 'btrfs filesystem du returned an unexpected fixture row'
sector=$(stat -f -c %S "$root")
assert_json 'Guard and btrfs filesystem du must agree within one filesystem block' "$figure" \
    --argjson own "$own" --argjson shared "$shared" --argjson sector "$sector" '
    def close($a; $b): ($a - $b | fabs) <= $sector;
    close(.own_bytes; $own) and close(.shared_bytes; $shared)
'
