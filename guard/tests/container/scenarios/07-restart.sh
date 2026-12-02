#!/usr/bin/env bash
source /proof/common.sh

configure 1 1 </dev/null
start_daemon
install_guard
register_app worker build
hold build 'Restart maintenance' 120
wait_for 5000 'the hold to reach worker' app_matches worker '.hold_reason == "Restart maintenance"'

running=$(acquire 0 batch --lease 60)
active=$(jq -er .ticket <<< "$running")
deadline=$(jq -er .lease_expires <<< "$running")
queued=$(acquire 10 checks | jq -er .ticket)
stop_daemon TERM
start_daemon
wait_for 10000 'Guard to return after the restart' adapter_ready
queue=$(guard_result 0 gate queue)
assert_json 'the queue and the active lease must survive the daemon restart' "$queue" \
    --arg active "$active" --arg queued "$queued" --arg deadline "$deadline" '
    ([.queue[].ticket] == [$queued])
    and ([.running[] | select(.ticket == $active) | .lease_expires] == [$deadline])
'
rules=$(guard_result 0 hold list)
assert_json 'Guard must restore its tag rule' "$rules" \
    'any(.active_holds[]; .tag == "build" and .reason == "Restart maintenance")'
app_matches worker '.hold_reason == "Restart maintenance"' ||
    fail 'the daemon did not retain the app hold'

guard_result 0 gate release "$active" >/dev/null
wait_for 5000 'the restored waiter to receive a grant' public_matches --arg id "$queued" \
    'any(.gate.running[]; .ticket == $id)'
guard_result 0 gate release "$queued" >/dev/null

running=$(acquire 0 batch --lease 12)
active=$(jq -er .ticket <<< "$running")
expires=$(date -u -d "$(jq -er .lease_expires <<< "$running")" +%s%3N)
queued=$(acquire 10 checks | jq -er .ticket)
(( $(milliseconds) < expires )) || fail 'the lease expired before the kill'
stop_daemon KILL
start_daemon
wait_for 10000 'Guard to return after SIGKILL' adapter_ready
queue=$(guard_result 0 gate queue)
assert_json 'the killed daemon must leave the lease active until expiry' "$queue" \
    --arg active "$active" --arg queued "$queued" '
    [.running[].ticket] == [$active] and [.queue[].ticket] == [$queued]
'
wait_for 17000 'the next grant after the lease expires' public_matches \
    --arg queued "$queued" '[.gate.running[].ticket] == [$queued] and .gate.queue == []'
wait_for 5000 'the lease expiry record' jq -es --arg active "$active" \
    'any(.[]; .id == $active and .outcome == "lease_expired")' "$jobs" >/dev/null
expired=$(jq -ers --arg active "$active" '
    [.[] | select(.id == $active and .outcome == "lease_expired")]
    | if length == 1 then .[0].finished_at else error("expected one lease expiry") end
' "$jobs")
(( $(date -u -d "$expired" +%s%3N) >= expires )) || fail 'the lease was reclaimed before its deadline'
