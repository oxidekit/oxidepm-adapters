#!/usr/bin/env bash
source /proof/common.sh
source /proof/cleanup-checks.sh

base=$PROOF_WORK/project
allowed=$base/allowed
readonly=$base/read-only
denied=$base/ungranted
mkdir -p "$allowed/fixture" "$readonly/fixture" "$denied/fixture"
for parent in "$allowed" "$readonly" "$denied"; do
    printf 'keep this file\n' > "$parent/fixture/output"
done
sha256sum "$allowed/fixture/output" "$readonly/fixture/output" "$denied/fixture/output" > fixture.sha256

configure 0 2 <<EOF
[ledger]
tick_seconds = 1
[ledger.clean]
allowed_parents = ["$allowed"]
min_age_days = 0
[ledger.lanes.allowed]
roots = ["$allowed/fixture"]
[ledger.lanes.readonly]
roots = ["$readonly/fixture"]
[ledger.lanes.denied]
roots = ["$denied/fixture"]
EOF
guard_bundle "$(jq -cn --arg allowed "$allowed" --arg readonly "$readonly" '[$allowed, $readonly]')" \
    "$(jq -cn --arg allowed "$allowed" '[$allowed]')"
start_daemon
install_guard "$PROOF_WORK/guard.tar.gz"
wait_for 10000 'the ledger to complete all three scans' ledger_ready
report=$(guard_result 0 ledger)
assert_json 'the ledger must report the ungranted lane unreachable' "$report" '
    .lanes.allowed.figure.reach == "ok" and .lanes.readonly.figure.reach == "ok"
    and .lanes.denied.figure.reach == "unreachable" and .lanes.denied.figure.files == 0
'

guard_result 0 ledger lane-state readonly=merged >/dev/null
plan=$(cleanup_plan)
assert_json 'cleanup must exclude a lane outside the allowed parents' "$plan" '
    any(.skipped[]; .lane == "readonly" and (.reason | contains("outside the allowed parents")))
'

# Allow the parent in configuration while leaving the installed grant intact.
sed -i "s|^allowed_parents = .*|allowed_parents = [\"$allowed\", \"$readonly\"]|" "$state/config.toml"
plan=$(cleanup_plan readonly)
approval=$(approve_cleanup "$plan")
code=0
reply=$(oxidepm guard ledger clean --apply "$(jq -er .plan_id <<< "$plan")" --approval "$approval" 2>&1) || code=$?
printf '%s\n' "$reply"
[[ $code == 2 && $reply == *'cleanup stays a dry run'* ]] ||
    fail 'cleanup must refuse the parent missing from the installed write grant'
shown=$(oxidepm --json approvals show "$approval")
assert_json 'the refused cleanup must leave its approval unused' "$shown" '.state == "approved"'
[[ ! -e $state/clean-jobs.json ]] || fail 'cleanup recorded a job outside its write grant'
sha256sum --check fixture.sha256
