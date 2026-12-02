# Guard container proof

Run from the adapters checkout on a Linux x86_64 host with Docker, Rust, jq,
GNU core utilities, and the `mei-mem-guard` service. The script exits with
code 75 if the service is inactive or the five-minute load exceeds 30.

```sh
export CARGO_TARGET_DIR="$build_root/adapters"
export OXIDEPM_CORE_TARGET_DIR="$build_root/core"
export OXIDEPM_GUARD_RELEASE_TARGET_DIR="$build_root/guard-release"
scripts/guard-container-test.sh "$proof_results"
```

Set `build_root` and `proof_results` to absolute paths on a build disk. The
script finds core in the sibling `oxidepm` checkout. The release target
override is optional. When omitted, the script uses a `guard-proof`
subdirectory of each Cargo target directory. The locked release builds use the
local Cargo cache and eight build jobs.

The runtime image defaults to `ubuntu:26.04`. Use `GUARD_PROOF_BASE_IMAGE` to
select another apt-based glibc image with a runtime compatible with the
host-built binaries. The image build needs the base image and apt packages for
jq and util-linux. The suite runs in a fresh unprivileged container with Docker
networking disabled. A compatible host kernel must support Guard's sandbox
grant. The suite reports aarch64 as skipped.

Each scenario starts a real daemon in a new private `OXIDEPM_HOME` and imports
the local Guard archive by SHA-256. The install scenario checks the grant
preview and accepts its fingerprint. The runner reports one result per
scenario and exits nonzero if a scenario fails or its result is missing.
The results directory contains the summary, container transcript and build
logs.

The floor scenario uses a load threshold of 0.01 and a RAM minimum above
physical memory. It removes those thresholds and checks the slot recovery
sequence. Containers read the host's pressure values, so the golden replay
tests exercise flapping with recorded inputs.

The fairness fixture gives two slots to a backlog across three projects.
It checks that a smaller project gets the first grant from the queue,
that both smaller projects wait less than eight seconds, and that the job
log has one successful record per job. The override scenario
uses the main socket and a local pseudoterminal to enter the approval
confirmation. The status-file scenario passes the live file to the same
schema checker used by the Rust integration tests.
