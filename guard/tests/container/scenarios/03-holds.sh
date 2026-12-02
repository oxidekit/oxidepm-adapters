#!/usr/bin/env bash
source /proof/common.sh

configure 0 2 </dev/null
start_daemon
install_guard
register_app worker build
register_app manual build
oxidepm hold manual --reason 'Human maintenance'

hold build 'Build maintenance' 120
wait_for 5000 'the tagged hold to reach worker' app_matches worker '.hold_reason == "Build maintenance"'
start_app worker
wait_for 5000 'worker to wait with its hold reason' app_matches worker '
    .state == "waiting" and .pid == null and .hold_reason == "Build maintenance"
'
deadline=$(($(milliseconds) + 2000))
guard_result 0 hold lift build >/dev/null
before_deadline "$deadline" 'worker to start within 2 seconds of the lift' is_running worker
app_matches manual '.hold_reason == "Human maintenance" and .hold_until == null' ||
    fail 'lifting the tag rule changed a human hold'

oxidepm stop worker
wait_for 5000 'worker to stop' app_matches worker '.state == "stopped"'
hold build 'Temporary maintenance' 5
wait_for 3000 'the expiring hold to reach worker' app_matches worker '.hold_reason == "Temporary maintenance"'
start_app worker
app_matches worker '.state == "waiting" and .pid == null and .hold_until != null' ||
    fail 'the expiring rule did not park the start'
wait_for 7000 'worker to start at expiry' is_running worker
app_matches manual '.hold_reason == "Human maintenance" and .hold_until == null' ||
    fail 'the expiring tag rule changed a human hold'
