# Sentinel command widget

Enable Sentinel before adding the widget. The command reads
`$OXIDEPM_HOME/adapters/state/sentinel/feed.json`, with `$HOME/.oxidepm` as the
default home. This is the tier-0 path. It uses a file read and avoids the daemon
round trip from `oxidepm sentinel bar`.

## Omarchy

Add this entry to a `bar.layout` section array such as `bar.layout.right` in
`~/.config/omarchy/shell.json`.

```json
{
  "id": "sentinel",
  "type": "command",
  "exec": "cat \"${OXIDEPM_HOME:-$HOME/.oxidepm}/adapters/state/sentinel/feed.json\" 2>/dev/null",
  "interval": 5
}
```

The widget displays the status text and shows the summary on hover. [Omarchy top bar](https://omarchy.org/manual/the-top-bar/)

## Waybar

Add `"custom/sentinel"` to a module list such as `modules-right` and merge this
module into your Waybar configuration.

```json
{
  "custom/sentinel": {
    "exec": "cat \"${OXIDEPM_HOME:-$HOME/.oxidepm}/adapters/state/sentinel/feed.json\" 2>/dev/null",
    "return-type": "json",
    "format": "{text}",
    "escape": true,
    "interval": 5
  }
}
```

Style the module using `#custom-sentinel.ok`, `#custom-sentinel.warning` and
`#custom-sentinel.critical`. [Waybar custom module](https://github.com/Alexays/Waybar/blob/master/man/waybar-custom.5.scd)

An adapter that reads alert records needs a read grant for Sentinel's existing
`alerts/` directory. See **Reading the sentinel spool** in the Notifier README
(`notifier/README.md`) for the local manifest and consent procedure.
