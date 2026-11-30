# Ledger examples

`redraw.sh` builds a small roadmap that stands at 71%, then starts a new road
with larger open rows. The new road records both numbers, the reason and the
approver, and `show` prints the drop to 43%. Run it with a throwaway
`OXIDEPM_HOME` after enabling the ledger adapter. Road commands need a human
actor, so run it from a terminal and not through an agent socket.

`oxidepm ledger road undo redraw-example` restores the first road.
