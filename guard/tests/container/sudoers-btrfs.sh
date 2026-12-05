#!/usr/bin/env bash
# Run only in the disposable sudoers proof container.
if [[ ! -f /.dockerenv ]]; then
    echo 'The sudoers check requires its proof container.' >&2
    exit 2
fi

if [[ ${1:-} != mounted ]]; then
    source /proof/btrfs.sh
    [[ $EUID == 0 ]]
    btrfs_fixture 256
    export LC_ALL=C
    mkdir -p "$mount/lane"
    printf 'sample output\n' > "$mount/lane/output"
    chown -R guardproof:guardproof "$mount/"
    sync -f "$mount"
    mount -o remount,ro "$mount"
    uuid=$(blkid -s UUID -o value "$loop")
    /usr/bin/btrfs filesystem usage -b "$mount" > "$PROOF_WORK/usage.expected"
    /usr/bin/btrfs device stats "$mount" > "$PROOF_WORK/device-stats.expected"
    /usr/bin/compsize -x -b "$mount/lane" > "$PROOF_WORK/compsize.expected"
    chmod a+r "$PROOF_WORK/"*.expected

    runuser -u guardproof -- bash "$0" mounted "$mount" "$uuid" &
    check_pid=$!
    while [[ ! -e $PROOF_WORK/candidate.ready ]]; do
        if ! kill -0 "$check_pid" 2>/dev/null; then
            wait "$check_pid"
            exit 1
        fi
        sleep 0.05
    done

    # Compare all permissions before installing any rule in the fixture.
    diff -u <(cat <<RULES
guardproof ALL=(root) NOPASSWD: NOEXEC: /usr/bin/btrfs filesystem usage -b $mount
guardproof ALL=(root) NOPASSWD: NOEXEC: /usr/bin/btrfs device stats $mount
guardproof ALL=(root) NOPASSWD: NOEXEC: /usr/bin/compsize -x -b $mount/lane
RULES
    ) <(sed -e '/^#/d' -e '/^$/d' "$PROOF_WORK/candidate")
    cat "$PROOF_WORK/candidate"
    visudo -cf "$PROOF_WORK/candidate"
    OXIDEPM_TEST_SUDOERS_FILE="$PROOF_WORK/candidate" guard-sudoers-lint-test --exact file_has_only_read_only_rules

    dropin=/etc/sudoers.d/guard-proof-btrfs
    [[ ! -e $dropin ]]
    install -m 0440 "$PROOF_WORK/candidate" "$dropin"
    touch "$PROOF_WORK/dropin.ready"
    status=0
    wait "$check_pid" || status=$?
    check_pid=
    rm -- "$dropin"
    exit "$status"
fi

source /proof/common.sh
mount=$2 uuid=$3
configure 0 2 <<CONFIG
[mounts]
fixture = "$mount"
[space.fixture]
mount = "fixture"
uuid = "$uuid"
[ledger.lanes.build]
roots = ["$mount/lane"]
CONFIG
guard_bundle "$(jq -cn --arg mount "$mount" '[$mount]')" '[]'
start_daemon
install_guard "$PROOF_WORK/guard.tar.gz"
oxidepm guard space --sudoers --user guardproof > "$PROOF_WORK/candidate"
guard-btrfs-chunks --check > missing
[[ $(grep -c '^MISSING ' missing) == 3 ]]
grep -q 'not installed' missing
sed -n '/^MISSING /p' missing
guard-btrfs-chunks > no-rule
tail -n "$(wc -l < "$PROOF_WORK/candidate")" no-rule | diff - "$PROOF_WORK/candidate"
[[ ! -e $state/chunks ]]
touch "$PROOF_WORK/candidate.ready"

wait_for 10000 'the disposable sudo rule' test -e "$PROOF_WORK/dropin.ready"
guard-btrfs-chunks --check > installed
[[ $(grep -c '^ok ' installed) == 3 ]]
[[ $(wc -l < installed) == 3 ]]
cat installed
guard-btrfs-chunks
for report in fixture-usage fixture-device-stats build-compsize; do
    kind=${report#*-}
    file=$state/chunks/$report.txt
    head -n 1 "$file" | grep -Eq '^generated=[0-9T:Z-]+ command=/usr/bin/'
    tail -n +2 "$file" | diff -u "$PROOF_WORK/$kind.expected" -
done
reply=$(guard_result 0 space --chunks)
assert_json 'Guard must display each fresh helper report' "$reply" '
    (.chunks | keys) == ["build-compsize.txt", "fixture-device-stats.txt", "fixture-usage.txt"]
    and (.chunks["fixture-usage.txt"] | contains("Device allocated"))
    and (.chunks["fixture-device-stats.txt"] | contains("write_io_errs"))
    and (.chunks["build-compsize.txt"] | contains("Disk Usage"))
'
[[ $(< "$mount/lane/output") == 'sample output' ]]
