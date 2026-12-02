#!/usr/bin/env bash
source /proof/common.sh

configure 0 4 2 <<'EOF'
[floors]
ram_available_min_bytes = 9223372036854775807
EOF
start_daemon
install_guard
wait_for 10000 'the memory freeze' public_matches '.state == "freeze" and .slots.build.limit == 0'
before=$(acquire 10 batch)
assert_json 'the gate must queue during the freeze before approval' "$before" '.reason == "machine_frozen"'
ticket=$(jq -er .ticket <<< "$before")

reason='Finish the scheduled build'
request=$(guard_result 0 override request --minutes 5 --reason "$reason")
approval=$(jq -er '.approval | select(test("^apr_[0-9a-f]{32}$"))' <<< "$request")
shown=$(oxidepm --json approvals show "$approval")
assert_json 'the pending approval must describe the requested override' "$shown" --arg reason "$reason" '
    .state == "pending" and .kind == "guard.freeze_override"
    and .requester == "adapter:guard" and .purpose == $reason
'

# Use the ordinary terminal confirmation on the daemon owner's main socket.
printf 'approve\n' | script -qec "oxidepm approvals approve $approval" /dev/null
shown=$(oxidepm --json approvals show "$approval")
assert_json 'the approval decision must be recorded' "$shown" '.state == "approved"'
guard_result 0 override apply "$approval" >/dev/null
shown=$(oxidepm --json approvals show "$approval")
assert_json 'applying the override must consume its approval' "$shown" '.state == "consumed"'
wait_for 5000 'a build grant during the measured freeze' public_matches --arg ticket "$ticket" '
    .state == "freeze" and .overrides.expires_at != null
    and any(.gate.running[]; .ticket == $ticket)
'
acquire 0 checks >/dev/null
