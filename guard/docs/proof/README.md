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
btrfs-progs, jq, and util-linux. The sudoers image also uses sudo and
btrfs-compsize. The suite uses fresh containers with Docker networking
disabled. A compatible host kernel must support Guard's sandbox grant and
btrfs. The suite reports aarch64 as skipped.

Set `OXIDEPM_DOCKER_LANE` to give the proof and recipe containers a lane label
and names beginning with `oxd-<lane>-`. The lane defaults to `guard` when the
variable is unset or empty. Use lowercase letters, digits, and hyphens, with a
letter or digit first. The proof launcher passes the lane to `--recipe`, and
`scripts/doc-commands-test.sh` accepts the same override when called directly.
Each proof run tags its own image and removes it only when its run owner label
matches. The launcher stops and removes its own containers by their returned
IDs. The recipe container is removed on exit.

The ledger, space, cleanup, and sudoers scenarios use privileged containers.
They attach disposable images to the host kernel's loop devices.
Keep the results directory private. Docker mounts its btrfs fixture
subdirectory with private propagation. The fixture starts one image at a time,
unmounts its nested mounts and filesystem, and detaches the device it
recorded. The runner checks the host for remaining proof mounts and loop
attachments and saves both listings.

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

The ledger compares own and shared bytes with `btrfs filesystem du --raw`
within one filesystem block. The space fixture compares all five byte
readings with `btrfs filesystem usage -b` and checks the alert and balance
suggestion while the filesystem has little unallocated space. The cleanup
fixture confirms approval at a pseudoterminal, then checks the filesystem
and the job report for actual reclaim, skipped mounts, and refused targets.

The sudoers fixture uses a separate image and an ordinary test account.
It checks that all three invocations are missing, validates the generated
file with lint and `visudo`, and installs a temporary rule inside the
container. It then compares the helper's reports with direct reads on the
read-only btrfs fixture and checks that Guard displays all three reports.

The unprivileged access checks exercise actor denials and their audit records,
protected paths and names, Guard process loss during active work, and lane
roots outside the installed filesystem grant.
