#!/usr/bin/env bash
source /proof/common.sh
source /proof/cleanup-checks.sh

lanes=$PROOF_WORK/project/lanes
mkdir -p "$lanes/by-path" "$lanes/by-name/proof-record"
printf 'protected by path\n' > "$lanes/by-path/output"
printf 'protected by name\n' > "$lanes/by-name/proof-record/output"
sha256sum "$lanes/by-path/output" "$lanes/by-name/proof-record/output" > protected.sha256

configure 0 2 <<EOF
[ledger]
tick_seconds = 1
[ledger.clean]
allowed_parents = ["$lanes"]
min_age_days = 0
[ledger.lanes.path]
roots = ["$lanes/by-path"]
[ledger.lanes.name]
roots = ["$lanes/by-name"]
EOF
access=$(jq -cn --arg lanes "$lanes" '[$lanes]')
guard_bundle "$access" "$access"
start_daemon
install_guard "$PROOF_WORK/guard.tar.gz"
wait_for 10000 'both ledger figures' ledger_ready

for lane in path name; do
    guard_result 0 ledger lane-state "$lane=merged" >/dev/null
    plan=$(cleanup_plan "$lane")
    id=$(jq -er .plan_id <<< "$plan")
    file=$state/plans/$id.json
    # Edit the saved fixture's estimate and obtain approval for the edited plan.
    jq '.items[0].expected_bytes += 1 | .total_expected_bytes += 1' "$file" > "$file.next"
    mv -- "$file.next" "$file"
    edited=$(oxidepm --json --dry-run guard ledger clean --request "$id" | jq -e '.result')
    [[ $(jq -er .digest <<< "$plan") != "$(jq -er .digest <<< "$edited")" ]] ||
        fail 'the edit did not change the saved plan digest'
    approval=$(approve_cleanup "$edited")
    printf '%s %s %s\n' "$lane" "$id" "$approval" >> approvals
    guard_result 0 ledger lane-state "$lane=active" >/dev/null
done

{
    printf 'protected_paths = ["%s"]\n' "$lanes/by-path"
    printf 'protected_names = ["proof-record"]\n'
    cat "$state/config.toml"
} > "$state/config.next"
mv -- "$state/config.next" "$state/config.toml"

while read -r lane id approval; do
    guard_result 0 ledger lane-state "$lane=merged" >/dev/null
    result=$(apply_cleanup "$id" "$approval")
    assert_json "cleanup must refuse the protected fixture ($lane)" "$result" --arg lane "$lane" '
        ([.report.items[].outcome] == ["not_attempted"])
        and if $lane == "path" then
            .report.refused | endswith("is protected")
        else
            .report.refused | endswith("stopped: protected content")
        end
    '
    sha256sum --check protected.sha256
done < approvals
