#!/usr/bin/env bash

ledger_ready() {
    oxidepm --json guard ledger |
        jq -e '.result.lanes | length > 0 and all(.[]; .figure != null)' >/dev/null
}

cleanup_plan() {
    local reply expected
    expected=$(jq -cn '$ARGS.positional | sort' --args "$@")
    reply=$(guard_result 0 ledger clean --plan)
    assert_json 'the cleanup plan must contain exactly the expected lanes' "$reply" \
        --argjson expected "$expected" '(.items | map(.lane) | sort) == $expected'
    printf '%s\n' "$reply"
}

approve_cleanup() {
    local plan=$1 details request approval shown
    details=$(jq -er .plan_id <<< "$plan")
    request=$(guard_result 0 ledger clean --request "$details")
    approval=$(jq -er '.approval_id | select(test("^apr_[0-9a-f]{32}$"))' <<< "$request")
    shown=$(oxidepm --json approvals show "$approval")
    assert_json 'the approval must name the exact cleanup plan digest' "$shown" \
        --arg digest "$(jq -er .digest <<< "$plan")" '
        .state == "pending" and .kind == "guard.cleanup"
        and .requester == "adapter:guard" and .subject_sha256 == $digest
    '
    printf 'approve\n' | script -qec "oxidepm approvals approve $approval" /dev/null >&2
    printf '%s\n' "$approval"
}

apply_cleanup() {
    local plan_id=$1 approval=$2 reply job shown
    reply=$(guard_result 0 ledger clean --apply "$plan_id" --approval "$approval")
    job=$(jq -er .job_id <<< "$reply")
    wait_for 10000 'the cleanup job to finish' jq -e --arg id "$job" '
        any(.jobs[]; .job_id == $id and .state != "running")
    ' "$state/clean-jobs.json" >/dev/null
    shown=$(oxidepm --json approvals show "$approval")
    assert_json 'cleanup must consume the human approval' "$shown" '.state == "consumed"'
    guard_result 0 ledger clean --status "$job"
}
