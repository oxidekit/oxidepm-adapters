#!/usr/bin/env bash
set -euo pipefail
umask 077

root=$(cd -- "$(dirname -- "$0")/../../.." && pwd)
fixture=$(mktemp -d)
trap 'rm -rf -- "$fixture"' EXIT
adapters=$fixture/adapters
mkdir -p "$adapters/scripts" "$adapters/docs/recipes" "$fixture/oxidepm" \
    "$fixture/bin" "$fixture/home" "$fixture/tmp"
cp "$root/scripts/"{guard-container-test.sh,guard-container-test.Dockerfile,doc-commands-test.sh} \
    "$adapters/scripts/"
cp "$root/docs/recipes/guard.md" "$adapters/docs/recipes/"
ln -s "$root/guard" "$adapters/guard"

export TEST_AWK
TEST_AWK=$(command -v awk)
cat > "$fixture/bin/stub" <<'STUB'
#!/usr/bin/env bash
set -euo pipefail
case ${0##*/} in
    awk)
        # Make only the host load preflight independent of actual load.
        if [[ ${2:-} == average=* ]]; then
            exit 1
        fi
        exec "$TEST_AWK" "$@"
        ;;
    systemctl|losetup|findmnt) exit 0 ;;
    uname) echo x86_64 ;;
    git) echo fixture ;;
    cargo)
        release=$CARGO_TARGET_DIR/release
        mkdir -p "$release"
        case $1 in
            build) touch "$release/"{oxidepm,oxidepmd,oxidepm-sandbox} ;;
            test)
                touch "$release/"{oxidepm-guard,schema}
                jq -nc --arg path "$release/schema" \
                    '{reason:"compiler-artifact",target:{name:"schema"},profile:{test:true},executable:$path}'
                ;;
            *) exit 1 ;;
        esac
        ;;
    docker)
        printf '%s\n' "$(IFS=$'\t'; echo "$*")" >> "$DOCKER_LOG"
        case "$1 ${2:-}" in
            'info --format') echo x86_64 ;;
            'image inspect')
                if [[ $3 == --format ]]; then
                    if [[ ${FOREIGN_IMAGE:-} == yes ]]; then
                        echo foreign-owner
                    else
                        awk -F '\t' -v image="${@: -1}" '
                            $1 == "build" && $5 == image { sub(/^.*=/, "", $7); print $7 }
                        ' "$DOCKER_LOG"
                    fi
                else
                    [[ $3 == ubuntu:26.04 ]]
                fi
                ;;
            'build --platform'|'image rm'|'rm '*) ;;
            'create --platform') echo "fixture-${DOCKER_LOG##*/}-${@: -1}" ;;
            'start --attach')
                case $3 in
                    *-baseline) names=(install floors holds gate-fairness gate-retry yield restart usage override status-file) ;;
                    *-btrfs) names=(ledger-btrfs space-btrfs clean-btrfs) ;;
                    *-negative) names=(negative-ai negative-protected negative-crash negative-grant) ;;
                    *) exit 1 ;;
                esac
                printf 'PASS %s\n' "${names[@]}"
                ;;
            'inspect --format')
                if [[ ${RUNNING_PHASE:-} == yes && ${@: -1} == *-btrfs ]]; then
                    echo true
                else
                    echo false
                fi
                ;;
            'stop --time') ;;
            'run --rm')
                printf '%s\n' "${OXIDEPM_DOCKER_LANE-unset}" > "$DOCKER_LOG.lane"
                for arg in "$@"; do
                    if [[ $arg == type=bind,src=*,dst=/doc-commands,readonly ]]; then
                        blocks=${arg#*src=}
                        blocks=${blocks%%,dst=*}
                        for block in "$blocks"/block-*.sh; do
                            line=${block##*-}
                            printf 'PASS block at line %d\n' "$((10#${line%.sh}))"
                        done
                        exit 0
                    fi
                done
                exit 1
                ;;
            *) exit 1 ;;
        esac
        ;;
esac
STUB
chmod +x "$fixture/bin/stub"
for cmd in awk cargo docker findmnt git losetup systemctl uname; do
    ln -s stub "$fixture/bin/$cmd"
done
export PATH="$fixture/bin:$PATH" HOME="$fixture/home" TMPDIR="$fixture/tmp"
export OXIDEPM_HOME="$HOME/oxidepm" CARGO_TARGET_DIR="$fixture/target/adapters" \
    OXIDEPM_CORE_TARGET_DIR="$fixture/target/core"
unset GUARD_PROOF_BASE_IMAGE OXIDEPM_GUARD_RELEASE_TARGET_DIR OXIDEPM_DOCKER_LANE

failures=0
check() {
    local description=$1
    shift
    if ! "$@"; then
        printf 'FAIL %s\n' "$description" >&2
        failures=$((failures + 1))
    fi
}

launch() {
    local name=$1 script=$2 status=0
    shift 2
    export DOCKER_LOG="$fixture/$name.docker"
    : > "$DOCKER_LOG"
    "$adapters/scripts/$script" "$@" > "$fixture/$name.output" 2>&1 || status=$?
    return "$status"
}

has_option() {
    [[ $'\t'$1$'\t' == *$'\t'"$2"$'\t'* ]]
}

container_name() {
    awk -F '\t' '{ for (i = 2; i < NF; i++) if ($i == "--name") print $(i + 1) }' <<< "$1"
}

check_container() {
    local call=$1 lane=$2 description=$3 name_pattern=$4
    check "$description has lane label" has_option "$call" $'--label\t'"oxidepm.lane=$lane"
    check "$description has a run name" grep -Eq "^oxd-$lane-$name_pattern\$" <<< "$(container_name "$call")"
    check "$description disables networking" has_option "$call" $'--network\tnone'
}

has_fixture_mount() {
    [[ $1 == *$'\t--mount\t'"type=bind,src=$fixture/results/guard-proof."*/btrfs,dst=/proof-work$'\t'* ]]
}

check_proof() {
    local case_name=$1 lane=$2 phase call image owner
    local -a removals=()
    check "$case_name creates three containers" test "$(grep -c $'^create\t' "$DOCKER_LOG")" -eq 3
    for phase in baseline btrfs negative; do
        call=$(grep -E "^create[[:space:]].*[[:space:]]$phase\$" "$DOCKER_LOG" || :)
        check_container "$call" "$lane" "$case_name $phase" "[[:alnum:]]+-$phase"
        removals+=($'rm\t'"fixture-$case_name.docker-$phase")
        if [[ $phase == btrfs ]]; then
            check 'btrfs preserves its privilege and user' has_option "$call" $'--privileged\t--user\troot'
            check 'btrfs uses the current fixture mount' has_fixture_mount "$call"
        else
            check "$phase stays unprivileged" test "$call" = "${call//$'\t--privileged\t'/}"
        fi
    done
    check "$case_name removes only its container IDs" test "$(grep $'^rm\t' "$DOCKER_LOG")" = \
        "$(printf '%s\n' "${removals[@]}")"
    IFS=$'\t' read -r image owner <<< "$(awk -F '\t' '$1 == "build" { print $5 "\t" $7 }' "$DOCKER_LOG")"
    check "$case_name owns the proof image" test "$owner" = \
        "org.oxidepm.guard-proof.run=$(container_name "$call" | sed 's/-negative$//')"
    check "$case_name removes only its proof image" test "$(grep $'^image\trm\t' "$DOCKER_LOG")" = \
        $'image\trm\t'"$image"
}

check_recipe() {
    local lane=$1 description=$2 call
    call=$(grep $'^run\t' "$DOCKER_LOG" || :)
    check_container "$call" "$lane" "$description" '[[:alnum:]]+'
    check "$description is removed on exit" has_option "$call" --rm
    check "$description stays unprivileged" test "$call" = "${call//$'\t--privileged\t'/}"
}

proof=guard-container-test.sh
recipe=doc-commands-test.sh
export OXIDEPM_DOCKER_LANE=test-lane
check 'proof completes' launch proof "$proof" "$fixture/results"
check_proof proof test-lane
check 'next proof completes' launch next "$proof" "$fixture/results"
check_proof next test-lane
check 'proof runs use distinct container names' test \
    "$(container_name "$(grep $'^create\t' "$fixture/proof.docker")")" != \
    "$(container_name "$(grep $'^create\t' "$DOCKER_LOG")")"
check 'proof runs use distinct image tags' test \
    "$(awk -F '\t' '$1 == "build" { print $5 }' "$fixture/proof.docker")" != \
    "$(awk -F '\t' '$1 == "build" { print $5 }' "$DOCKER_LOG")"

check 'delegated recipe completes' launch delegated "$proof" --recipe "$fixture/results"
check_recipe test-lane 'delegated recipe'
check 'direct recipe completes' launch direct "$recipe" proof:test
check_recipe test-lane 'direct recipe'
check 'recipe runs use distinct container names' test \
    "$(container_name "$(grep $'^run\t' "$fixture/delegated.docker")")" != \
    "$(container_name "$(grep $'^run\t' "$DOCKER_LOG")")"

unset OXIDEPM_DOCKER_LANE
check 'proof defaults with no lane' launch default "$proof" "$fixture/results"
check_proof default guard
export OXIDEPM_DOCKER_LANE=''
check 'recipe defaults with an empty lane' launch empty "$recipe" proof:test
check_recipe guard 'recipe with an empty lane'
check 'delegated recipe defaults with an empty lane' launch delegated-empty "$proof" --recipe "$fixture/results"
check_recipe guard 'delegated recipe with an empty lane'
check 'proof exports its resolved lane' test "$(< "$DOCKER_LOG.lane")" = guard

for invalid in 'invalid/lane' Guard guárd -guard; do
    export OXIDEPM_DOCKER_LANE="$invalid"
    for script in "$proof" "$recipe"; do
        status=0
        launch "invalid-$script" "$script" "$fixture/results" || status=$?
        check "$script refuses lane '$invalid'" test "$status" -eq 2
        check "$script refuses lane '$invalid' before Docker" test ! -s "$DOCKER_LOG"
    done
done

unset OXIDEPM_DOCKER_LANE
export FOREIGN_IMAGE=yes RUNNING_PHASE=yes
status=0
launch running "$proof" "$fixture/results" || status=$?
check 'an active btrfs container fails the proof' test "$status" -ne 0
check 'the active container is stopped by ID' test "$(grep $'^stop\t' "$DOCKER_LOG")" = \
    $'stop\t--time\t30\tfixture-running.docker-btrfs'
check 'the failed proof removes only its container IDs' test "$(grep $'^rm\t' "$DOCKER_LOG")" = \
    $'rm\tfixture-running.docker-baseline\nrm\tfixture-running.docker-btrfs'
check 'a foreign image is kept' test -z "$(grep $'^image\trm\t' "$DOCKER_LOG")"

if ((failures)); then
    exit 1
fi
echo 'PASS Guard launcher checks'
