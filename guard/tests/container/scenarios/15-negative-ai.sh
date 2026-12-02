#!/usr/bin/env bash
source /proof/common.sh

configure 1 1 </dev/null
start_daemon
install_guard
hold build 'Maintenance' 120
ticket=$(acquire 0 batch --lease 60 | jq -er .ticket)

refuses_actor() {
    local operation=$1 code=0 reply
    shift
    reply=$(OXIDEPM_ACTOR="ai:proof-$operation" oxidepm guard "$@" 2>&1) || code=$?
    printf '%s\n' "$reply"
    [[ $code != 0 && $reply == *"may not run the verb 'guard'"* ]] ||
        fail "Guard did not refuse $operation at the actor boundary"
    wait_for 5000 "the $operation denial in the audit log" jq -es \
        --arg label "proof-$operation" '
        any(.[]; .decision == "deny" and .op == "adapter invoke" and .selector == "guard"
            and .actor.class == "ai" and .actor.label == $label and .deny.code == "E_POLICY_DENIED")
    ' "$OXIDEPM_HOME/audit/audit-security.jsonl" >/dev/null
}

refuses_actor hold-add hold add checks --reason Maintenance \
    --until "$(date -u -d '+120 seconds' +%Y-%m-%dT%H:%M:%SZ)"
refuses_actor hold-lift hold lift build
refuses_actor gate-acquire gate acquire --project checks --class build
refuses_actor gate-release gate release "$ticket"
refuses_actor override-request override request --minutes 5 --reason Maintenance
refuses_actor override-apply override apply apr_00000000000000000000000000000000
refuses_actor cleanup-plan ledger clean --plan
refuses_actor cleanup-apply ledger clean --apply 00000000000000000000000000000000 \
    --approval apr_00000000000000000000000000000000

holds=$(guard_result 0 hold list)
assert_json 'the existing hold must remain the only hold' "$holds" '
    [.active_holds[].tag] == ["build"]
'
queue=$(guard_result 0 gate queue)
assert_json 'the existing ticket must remain the only ticket' "$queue" --arg ticket "$ticket" '
    [.running[].ticket] == [$ticket] and .queue == []
'
[[ ! -e $state/plans && ! -e $state/clean-jobs.json ]] ||
    fail 'a refused actor created a cleanup plan or job'
