#!/usr/bin/env bash
source /proof/common.sh

# The memory threshold guarantees a freeze even on a completely idle host.
configure 0 4 2 <<'EOF'
[floors]
load_1m_max = 0.01
ram_available_min_bytes = 9223372036854775807
EOF
start_daemon
install_guard
wait_for 10000 'combined freeze with zero slots' public_matches '
    .state == "freeze" and .slots.build.limit == 0
    and .metrics.ram_available_bytes.state == "freeze"
    and (.metrics.load_1m.value | type == "number")
'

# The new configuration takes effect when Guard starts again. Its saved state
# retains the frozen pool, then sampling steps it back up.
oxidepm adapter disable guard
configure 0 4 2 </dev/null
enable_guard
wait_for 10000 'the first slot to return while throttled' public_matches '
    .state == "throttle" and .slots.build.limit == 1
'
wait_for 18000 'full pool capacity to return' public_matches '.state == "ok" and .slots.build.limit == 4'
status=$(guard_result 0 status)
assert_json 'the pool must recover one slot per change' "$status" '
    .slot_reasons | map(select(.pool == "build") | [.from, .to])
    | .[-4:] == [[0, 1], [1, 2], [2, 3], [3, 4]]
'
