# Relay text preparation

This optional adapter library prepares a one-line message for a fixture
transport. Input must be UTF-8. The default limit is 4 KiB and the maximum
is 8 KiB. Preparation removes terminal control sequences and invisible
formatting characters. Tabs and line breaks become spaces. Each message
carries a fixed provenance prefix and one pair of bracketed-paste markers.

The digest binds the pane, endpoint, expected recipient, peer, sanitized
message and Enter decision. The default action is paste only. When the
caller explicitly authorizes Enter, the runner has to confirm matching
foreground evidence again after the paste. A blocked Enter can follow
a successful paste. The evidence checks do not determine prompt contents
or eliminate changes between inspection and delivery.

The runner contract takes the already framed bytes. A future transport
must preserve a single layer of framing. This library ships with a fake
runner in its tests.
