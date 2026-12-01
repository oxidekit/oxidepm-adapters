# Publish a ledger export to the web view

Run the timer as the user who runs OxidePM. Enable Ledger and the web view
before starting the timer. Set `name` in the script to your ledger name and use
the same `OXIDEPM_HOME` as the daemon. The web view reads
`<ui-web state>/sources/roadmap-NAME.json`.

Save this script as `~/.local/bin/ledger-export-web` and make it executable.

```sh
#!/bin/sh
set -eu
umask 077

name=NAME
sources="${OXIDEPM_HOME:-$HOME/.oxidepm}/adapters/state/ui-web/sources"
mkdir -p -- "$sources"
tmp=$(mktemp -- "$sources/.roadmap-$name.XXXXXXXX")
trap 'rm -f -- "$tmp"' EXIT
trap 'exit 1' HUP INT TERM

oxidepm ledger export "$name" --format json > "$tmp"
test -s "$tmp"
chmod 0600 "$tmp"
mv -fT -- "$tmp" "$sources/roadmap-$name.json"
```

The rename publishes a complete file from the same directory. If the export
fails, the previous copy stays available. The script publishes the first page,
including its cursor when there are more rows. The timer runs the CLI and
writes the feed as the user. Ledger only accesses its own state.

Save the following units in `~/.config/systemd/user/`.

`ledger-export-web.service`

```ini
[Unit]
Description=Publish a ledger export for the web view

[Service]
Type=oneshot
ExecStart=%h/.local/bin/ledger-export-web
UMask=0077
```

`ledger-export-web.timer`

```ini
[Unit]
Description=Refresh the ledger export for the web view

[Timer]
OnStartupSec=1min
OnUnitActiveSec=1min

[Install]
WantedBy=timers.target
```

For a non-default OxidePM home, set `Environment=OXIDEPM_HOME=/path/to/home`
under `[Service]`. Make sure the user service can find `oxidepm` on its
`PATH`, or use its absolute path in the script. Start the timer with
`systemctl --user daemon-reload` and
`systemctl --user enable --now ledger-export-web.timer`.
