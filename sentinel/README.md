# Sentinel

Sentinel tracks crash loops for OxidePM apps that opt in. It records transitions in private
adapter state and labels each entry **would publish**. The ledger is local and has no recipients.

## Enable and configure

Import a Sentinel adapter package, then enable it with the permission fingerprint shown by
`oxidepm adapter info sentinel`. Sentinel asks the daemon for read-only status and receives
lifecycle events for opted-in apps. Its filesystem grant is limited to its state directory.
It requires sandbox enforcement for filesystem access, networking and process spawning.
A Linux host must support pathname Unix socket restrictions to enable this grant.

In the app's TOML configuration, add the opt-in table under the app entry.

```toml
[apps.adapters.sentinel]
```

For an optional configuration, place `config.toml` in
`<OXIDEPM_HOME>/adapters/state/sentinel/` and restart the adapter. The following settings are the defaults.

```toml
poll_interval_secs = 60
debounce_ms = 5000
rate_limit_secs = 300
value_step = 1
```

The poll interval and value step must be positive. Zero disables debounce or rate limiting
when used for the corresponding setting. Sentinel polls on startup and at the configured
interval. A failed poll leaves the last known observations in place. The crash-loop value is
the daemon's restart count.

A stable new crash loop records **NEW**. Increased severity or a value increase of at least
`value_step` since the last recorded alert records **WORSENING**. Stable recovery records
**RESOLVED** for a previously recorded item. The per-item rate limit applies to each transition.

## Commands

All commands support the global `--json` flag.

| Command | Result |
| --- | --- |
| `oxidepm sentinel status` | Show the status source, open-item count and retained ledger count. |
| `oxidepm sentinel items` | Show current observations and any operator feedback. |
| `oxidepm sentinel sent` | Show retained would-publish entries and their evidence IDs. |
| `oxidepm sentinel resolve ID` | Close an item and, if previously recorded, queue a resolution under the rate limit. |
| `oxidepm sentinel wrong ID` | Mark an item as a false alarm and suppress it for the current episode. |

Both feedback commands suppress the current episode until the crash-loop condition clears.
The global `--dry-run` flag previews either command. Feedback applies to individual items.

`sent.jsonl` is append-only and rotates at 64 KiB. Sentinel retains one previous segment,
`sent.jsonl.1`. Records carry a sequence, a timestamp in Unix milliseconds, the transition,
an empty recipient list and evidence identifiers. Sentinel keeps live items and their alert
baselines in `items.json` so restarting the adapter or rotating the ledger preserves deduplication.
