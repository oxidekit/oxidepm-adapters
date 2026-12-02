#!/usr/bin/env bash
source /proof/common.sh

configure 0 2 </dev/null
start_daemon
import_guard
cat grant.txt
grep -Fq 'may set and clear app holds. Only the apps that list it.' grant.txt ||
    fail 'the grant preview did not describe the scope of app holds'
grep -Fq -- "--accept $fingerprint" grant.txt ||
    fail 'the grant preview did not show the accepted fingerprint'
enable_guard

info=$(oxidepm --json adapter info guard)
assert_json 'Guard must run with its accepted grant and required enforcement' "$info" '
    .enabled and .state == "ready"
    and .grant.host == {level: "read", scope: "opted-in", admission: true}
    and .enforced.allow_unenforced == false
    and (["fs_read", "fs_write", "network", "spawn"] - .enforced.enforced == [])
'
status=$(guard_result 0 status)
assert_json 'Guard status must answer with a versioned snapshot' "$status" '.public.schema_version == 1'
