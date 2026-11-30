# Guard

Guard is a Linux service adapter for machine resource and build admission rules.
It currently validates its configuration and serves two commands.

- `oxidepm guard status` prints a JSON object with `schema_version` set to 1.
  With `--json`, the CLI places the same object under `result`.
- `oxidepm guard explain` prints a short message about Guard's decisions.

The `gate`, `ledger`, `space`, `hold`, and `yield` subcommands are declared and
return an unavailable message. Sampling and rule evaluation are planned for later.

## Configuration

Write `config.toml` in `$OXIDEPM_HOME/adapters/state/guard/` before enabling Guard.
The service reads it on startup. A missing or empty file uses defaults. An
invalid file prevents startup and a named error is written to the adapter's
stderr log at `$OXIDEPM_HOME/adapter-logs/guard/stderr.log`.

```toml
protected_paths = ["/srv/build/evidence"]

[floors]
load_1m_max = 8.0
ram_available_min_bytes = 2147483648
swap_used_max_bytes = 1073741824

[floors.disk_free_min_bytes]
scratch = 10737418240

[mounts]
scratch = "/srv/build"

[tags]
builder = ["build", "agent:build"]

[slot_rules.build]
min_slots = 0
max_slots = 4
throttle_slots = 2
freeze_slots = 0
```

| Key | Accepted values | Default |
| --- | --- | --- |
| `floors.load_1m_max` | Finite positive one-minute load threshold | Unset |
| `floors.ram_available_min_bytes` | Positive integer byte count | Unset |
| `floors.swap_used_max_bytes` | Nonnegative integer byte count | Unset |
| `floors.disk_free_min_bytes` | Mount names mapped to positive integer byte counts | Empty |
| `mounts` | Mount names mapped to absolute paths | Empty |
| `tags` | OxidePM app names mapped to lists of distinct Guard tags | Empty |
| `slot_rules` | Named pools with required `min_slots` and `max_slots` and optional `throttle_slots` and `freeze_slots` | Empty |
| `protected_paths` | List of absolute literal paths | Empty |

Mount names, pool names, and tag segments use 1 to 64 ASCII letters, digits,
underscores, or hyphens and cannot begin with a hyphen. Colons may separate
segments within a Guard tag of up to 64 bytes. Paths may not contain `..`
components or control characters. Paths are validated as text at startup.

Slot counts are unsigned 32-bit integers. Each rule must satisfy
`min_slots <= freeze_slots <= throttle_slots <= max_slots`. An omitted
`freeze_slots` uses `min_slots` and an omitted `throttle_slots` uses `max_slots`.
Unknown keys and invalid values prevent startup.

Guard's filesystem grant covers its own state directory. Configured paths
are declarations and do not change that grant. The manifest requests no
network, process spawning, or admission permission.

## State

On its first startup, Guard creates `state.json` alongside `config.toml` with
owner-only permissions. The initial state contains `"schema_version": 1`.
Guard syncs a temporary file in the same directory, renames it over the
destination, and syncs the directory. Startup reads only the committed file.
Invalid state or an unsupported schema version prevents startup and leaves the
file intact.
