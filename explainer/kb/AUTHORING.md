# Advice rules

Explainer compiles its knowledge base into the adapter. Add a new
`[[rules]]` entry and run the advisor contract tests. [Advice rules](advice.toml)

- Give each rule a unique ID of 1 to 64 ASCII letters, digits, dots, underscores,
  colons or hyphens.
- Choose a pattern from the table below, a threshold from 1 through 1000, and a
  window of 1 through 90 days. A day is 24 hours.
- Use the name of a bundled adapter.
- Write one line of `why` of up to 120 characters. Explain when the adapter
  addresses the finding.
- An optional `docs` route must be an existing page under
  `https://oxidepm.com/docs/`. Verify it in the site sources and update the
  allow-list and schema when adding a route. [Advice schema](../schemas/advice.schema.json)

| Pattern | What counts |
| --- | --- |
| `manual_restart` | Distinct positive audit sequences per valid app name for allowed human restart decisions. Dry runs and result records are excluded. |
| `crash_loop_repeat` | Distinct Sentinel `NEW` crash-loop items per app. |
| `unhealthy_repeat` | Distinct Sentinel `NEW` unhealthy items per app. |
| `disk_floor_repeat` | Distinct Sentinel `NEW` disk items across the host. No shipped rule uses this pattern. |

Sentinel item identity is the sanitized item ID and its `first_seen` timestamp,
shared by sent records and retained bundles. The advisor evaluates the window
against the audit timestamp or `first_seen`. A recommendation needs enough
counted events and at least one valid evidence ID from those events.
