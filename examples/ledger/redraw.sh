#!/bin/sh
# Reproduce a roadmap redraw that lowers the percentage from 71% to 43%.
# Run it against a throwaway OxidePM home with the ledger adapter enabled.
set -eu

name=${1:-redraw-example}
checksum=9d0dcae052b3891e0a73fc857358e796add5504f2639f010695c21c25fd1c008

row() { # id weight steps state evidence
  printf '{"id":"%s","title":"Work item %s","group":"Release","stage":"Build","weight":%s,"steps":%s,"state":"%s","detail_public":"","detail_private":"","locked":false,"updated_by":"operator","updated_at":1796054400000,"depends_on":[],"evidence":[%s],"feeder":null,"last_moved":null}' \
    "$1" "$1" "$2" "$3" "$4" "$5"
}
proof="{\"kind\":\"gate\",\"ref\":\"gate-result.json\",\"checksum\":\"$checksum\"}"

# Ten finished rows and four open rows: 10 / 14 is 71%.
for n in 0 1 2 3 4 5 6 7 8 9; do
  oxidepm ledger add "$name" "$(row "done$n" 1 10 done "$proof")"
done
for n in 0 1 2 3; do
  oxidepm ledger add "$name" "$(row "open$n" 1 0 open "")"
done
oxidepm ledger show "$name"

# Redraw the remaining work as three larger rows. The ten finished rows are
# folded away, so the percentage falls to 10 / 23, which is 43%.
rows="[$(row alpha 4 0 open ""),$(row beta 4 0 open ""),$(row gamma 5 0 open "")]"
oxidepm ledger road new "$name" --reason "The scope was redrawn after review" --rows "$rows"
oxidepm ledger show "$name"
oxidepm ledger history "$name" --after 14
