# OxidePM deploy adapter

The `deploy` and `diff` verbs deploy to and inspect remote Git checkouts over SSH.

## Migration to runs-remote

Use `oxidepm runs-remote diff HOST` to inspect a checkout. To deploy, run
`oxidepm runs-remote deploy HOST --request`, approve the printed ID with
`oxidepm approvals approve ID`, then run
`oxidepm runs-remote deploy HOST --approval ID`. Repeat the same target options
on both deploy calls. With neither approval flag, deploy displays the plan.

The old verbs keep their existing behavior and print a migration notice. The
aliases are removed in 0.6.0.
