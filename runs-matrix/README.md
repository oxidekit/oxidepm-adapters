# Container smoke matrix library

`oxidepm-adapter-runs-matrix` plans and judges a smoke matrix against a caller-supplied backend. The fixture integration tests use local artifacts and in-memory container state. A real engine backend and adapter integration are separate work.

The page [Gate a release](../docs/recipes/gate-a-release.md) shows where the matrix fits among the release checks.

## Matrix file

The [sample matrix](tests/fixtures/matrix.toml) installs an old artifact, starts it, checks its health, updates it and uninstalls it. The [old](tests/fixtures/old.txt) and [new](tests/fixtures/new.txt) artifacts are small fixture files.

| Field | Rule |
| --- | --- |
| `name`, `cells[].id` | Use 1–64 lowercase letters, digits, dashes or underscores. Start with a letter or digit. Cell IDs must be unique. |
| `artifact`, `artifact_new` | Give a file or directory below the canonical project directory. The backend receives read-only mounts at `/artifact` and `/artifact-new`. Supply `artifact_new` together with `[steps.update]`. |
| `parallel` | Run 1–4 cells concurrently. The default is 2. |
| `timeout_secs` | Set the default per-step deadline to 1–1500 seconds. Any step can override it with its own `timeout_secs` in the same range. |
| `cells[].arch` | Use `x86_64` or `aarch64`. The backend supplies verified native or emulated capability for each architecture. |
| `cells[].image` | Pin with `name@sha256:` followed by exactly 64 lowercase hexadecimal digits. For a local tag, use `local/name:tag` and set `pinned = false` on that cell. The backend uses locally available images. |
| `cells[].network` | Omit this field or set it to `false`. |
| `steps.<step>.argv` | Specify the in-container program and its arguments as an array of 1–64 strings, each up to 4096 bytes. The backend receives the array directly. |
| `steps.<step>.pass_line` | Supply a nonempty Runs line pattern of up to 256 characters. An anchored regex such as `^healthy$` requires the complete line. |

The UTF-8 spec must be a regular file of at most 64 KiB. It can declare 1–32 cells. Use project-relative paths or absolute paths beneath the project directory. Paths containing `..` and links resolving outside the project are refused. The library resolves paths while loading and rechecks the resolved artifacts before calling the backend. Keep the project and selected artifacts stable while a run is active.

## Calling the library

Use `Plan::load(project_dir, spec_path)` to validate the file. Call `plan.dry_run()` for a JSON plan with cell order, canonical mounts, offline settings, commands, patterns and deadlines. Loading and rendering require only local project reads.

Call `plan.run(backend, options)` to execute. Give `RunOptions` a unique `run_id` for the backend, an existing caller-controlled `evidence_root`, a wall timeout up to 3500 seconds, and an `AtomicBool` for cancellation. Use `None` for an absent backend. Set the stop flag to end admission of new cells and signal active calls. The backend must poll or otherwise honor the supplied `Budget` and finish cancellation before returning. Probe, create and start each get up to 15 seconds within the run deadline. Cleanup gets a separate five-second deadline per owned container, including after a stop.

Every create carries a run ID and a cell ID. Return a 12–64 character lowercase hexadecimal ID only after creating and labelling a container for that owner. A failed or partial create is the backend's responsibility. Verify that the ID resolves to the exact owner on each subsequent call, including removal. Prefer a full ID. The library rejects repeated IDs and IDs that overlap by prefix within a run. Stop and remove by ID. The grid records the confirmed ID for each created container. Cleanup errors fail the cell and appear alongside the ID.

## Evidence and verdicts

The library writes a new private `<evidence_root>/<run_id>/` directory for each run. It contains `grid.json`, per-step logs and a checksummed Runs summary under `summaries/`. An existing run directory refuses a second run with the same ID. `Report::table()` renders the grid in spec order. Evidence paths in the grid and summary are relative to the run directory.

A cell passes after each enabled step exits zero and matches its required line, and cleanup succeeds. A failed step skips the remaining steps and proceeds to cleanup. Step logs are capped at 1 MiB. Overflow fails the step. An unavailable backend or unverified architecture yields `not-run`. The matrix returns `PASS` when all cells pass, `PARTIAL PASS` when at least one passes and the rest are `not-run`, and `FAIL` when any cell fails or zero cells pass.

## Running the fixture

```sh
cargo test -p oxidepm-adapter-runs-matrix --locked --offline
```

The integration tests drive the sample spec and fake backend through the public library API. They cover concurrent cells, offline request settings, evidence, timeouts, cancellation and cleanup. The proof level is integration-tested with a fake backend.
