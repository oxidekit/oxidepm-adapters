#!/usr/bin/env bash
source /proof/common.sh

job=
stop_job() {
    if [[ -n $job ]]; then
        kill -TERM "$job" 2>/dev/null || :
        wait "$job" || :
    fi
    cleanup
}
trap stop_job EXIT

recorded_guard() {
    jq -er '.apps[] | select(.name == "guard") | .pid' "$OXIDEPM_HOME/adapter-pids.json"
}

guard_failed() {
    oxidepm --json adapter info guard | jq -e '.enabled and .state == "failed"' >/dev/null
}

guard_pid_changed() {
    local pid
    pid=$(recorded_guard 2>/dev/null) && [[ $pid != "$1" ]]
}

configure 1 1 </dev/null
start_daemon
install_guard
register_app running free
register_app fresh free
register_app held build
start_app running
wait_for 5000 'the first app to run' is_running running
app_pid=$(app_status running | jq -er .pid)
hold build 'Committed hold' 120
wait_for 5000 'the daemon to commit the hold' app_matches held '.hold_reason == "Committed hold"'

guard-run --project batch --class build --lease 120 --no-fail-open -- bash -c '
    printf "%s\n" "$$" > job.pid
    while [[ ! -e job.finish ]]; do sleep 0.1; done
    touch job.completed
' &
job=$!
wait_for 5000 'the admitted job to start' test -s job.pid
job_pid=$(< job.pid)

# Exhaust the normal restart budget so the assertions run during a sustained outage.
for ((attempt=1; attempt<=6; attempt++)); do
    pid=$(recorded_guard)
    [[ $pid =~ ^[1-9][0-9]*$ ]] || fail 'no valid PID for the fixture Guard'
    kill -KILL "$pid"
    if ((attempt < 6)); then
        wait_for 22000 'the daemon to launch the replacement Guard' guard_pid_changed "$pid"
        wait_for 10000 'the replacement Guard to become ready' adapter_ready
    fi
done
wait_for 10000 'Guard to exhaust its restart budget' guard_failed

app_matches running --argjson pid "$app_pid" '.state == "running" and .pid == $pid' ||
    fail 'the running app changed when Guard died'
kill -0 "$job_pid" || fail 'the admitted job stopped when Guard died'
start_app fresh
wait_for 5000 'the unheld app to start with Guard down' is_running fresh
start_app held
app_matches held '.state == "waiting" and .pid == null and .hold_reason == "Committed hold"' ||
    fail 'the daemon lost its committed hold when Guard died'
oxidepm release held
wait_for 5000 'the held app to start after the operator lift' is_running held

guard-run --project checks --class build -- touch wrapper.completed 2> wrapper.stderr
cat wrapper.stderr
[[ -e wrapper.completed ]] && grep -Fxq 'guard unavailable, running without a gate' wrapper.stderr ||
    fail 'the wrapper must warn and run the command while Guard is down'
touch job.finish
wait "$job"
job=
[[ -e job.completed ]] || fail 'the admitted job did not finish normally'
