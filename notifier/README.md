# Notifier

Notifier sends lifecycle notifications to Telegram, Discord, Slack and webhooks.
See [channel configuration](../README.md#the-notifier) for the default setup.

## Reading the sentinel spool

Spool reading is off by default. To use it, first start Sentinel once so it
creates `adapters/state/sentinel/alerts` under your OxidePM home. Keep that
directory in place so the sandbox grant continues to apply to new records.

From the adapters repository, build a local package with the deployment-specific
manifest. The helper requires `jq` and grants read access to the one canonical
alerts directory. It gives Notifier no access to the rest of Sentinel's state.

```sh
export OXIDEPM_HOME="${OXIDEPM_HOME:-$HOME/.oxidepm}"
cargo build --release -p oxidepm-adapter-notifier
package=target/notifier-local
mkdir -p "$package"
notifier/tools/spool-manifest.sh "$OXIDEPM_HOME" > "$package/manifest.json"
install -m 755 "${CARGO_TARGET_DIR:-target}/release/oxidepm-notifier" "$package/"
tar -czf "$package/notifier.tar.gz" -C "$package" manifest.json oxidepm-notifier
```

If Notifier is already installed, run `oxidepm adapter remove notifier` without
`--purge` to keep its configuration, credentials and state. Import the local
package with `--allow-reserved-name` because the unsigned package uses the
reserved name `notifier`. Enable it in a terminal, check the new read path in
the grant preview and accept the prompt.

```sh
digest=$(sha256sum "$package/notifier.tar.gz" | cut -d ' ' -f 1)
oxidepm adapter import "$package/notifier.tar.gz" --sha256 "$digest" --allow-reserved-name
oxidepm adapter enable notifier
```

Add the table to Notifier's `config.toml`. Use the exact path printed by
`jq -r '.permissions.fs.read[-1]' "$package/manifest.json"` as `dir`.

```toml
[spool]
enabled = true
dir = "/absolute/oxidepm-home/adapters/state/sentinel/alerts"
sentinel_apps = ["api"]
```

Configure a channel and restart Notifier with `oxidepm adapter disable notifier`
followed by `oxidepm adapter enable notifier`. For each app in `sentinel_apps`,
Notifier sends alerts from Sentinel and suppresses that app's lifecycle messages.
The list defaults to empty. Check that Sentinel is configured for each app you list.

With a channel configured, Notifier polls every two seconds. The existing
severity, event and rate filters apply. For spool alerts, use Sentinel's kind in
the `events` filter, for example
`crash_loop`, `tree_cpu` or `log_pattern:overload`. A gap at the start of the
retained spool produces one warning with event type `sentinel_gap`. Spool
filenames and delivery IDs are scoped to a single Sentinel spool.

Notifier checkpoints the last processed sequence and up to 1024 recent delivery
IDs in its own state directory before queueing the alerts. Delivery to external
channels is best effort across a crash. An alert can be lost after checkpointing
and before a channel receives it.

To revoke the read grant, set `enabled = false`, remove the spool path from the
local manifest and rebuild the archive. Remove the installed Notifier without
`--purge`, re-import the archive with its new digest and enable it with the
reduced grant.
