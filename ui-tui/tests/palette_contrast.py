#!/usr/bin/env python3
"""Check dashboard palette contrast for developers. Cargo tests do not read host themes."""

import argparse
from pathlib import Path
import re
import sys
import tomllib


MIN_CONTRAST = 3.0
COLORS = ("yellow", "green", "red", "cyan", "blue")
PAIRS = {
    "foreground": ("foreground", "background"),
    "selected": ("background", "foreground"),
    **{color: (color, "background") for color in COLORS},
    **{f"bright_{color}": (f"bright_{color}", "background") for color in COLORS},
}
REQUIRED_COLORS = ("background", "foreground", "muted", *COLORS)


def luminance(color):
    def linear(channel):
        if channel <= 0.04045:
            return channel / 12.92
        return ((channel + 0.055) / 1.055) ** 2.4

    red, green, blue = (linear(int(color[i : i + 2], 16) / 255) for i in (1, 3, 5))
    return 0.2126 * red + 0.7152 * green + 0.0722 * blue


def theme_luminances(path):
    with path.open("rb") as stream:
        palette = tomllib.load(stream)
    missing = [key for key in REQUIRED_COLORS if key not in palette]
    if missing:
        raise ValueError(f"{path}: missing {', '.join(missing)}")

    values = {}
    for key in (*REQUIRED_COLORS, *(f"bright_{color}" for color in COLORS)):
        if key not in palette:
            continue
        color = palette[key]
        if not isinstance(color, str) or not re.fullmatch(r"#[0-9a-fA-F]{6}", color):
            raise ValueError(f"{path}: {key} must be a #RRGGBB colour")
        values[key] = luminance(color)
    return values


def load_allowlist(path):
    allowed = {}
    for number, line in enumerate(path.read_text(encoding="utf-8").splitlines(), 1):
        line = line.strip()
        if not line or line.startswith("#"):
            continue
        fields = line.split(maxsplit=2)
        if len(fields) != 3 or fields[1] not in PAIRS:
            raise ValueError(f"{path}:{number}: expected theme, pair, and reason")
        theme, pair, reason = fields
        if (theme, pair) in allowed:
            raise ValueError(f"{path}:{number}: duplicate entry for {theme} {pair}")
        allowed[theme, pair] = reason
    return allowed


def check(directory, allowed):
    themes = sorted(theme for theme in directory.iterdir() if theme.is_dir())
    if not themes:
        raise ValueError(f"{directory}: no theme directories found")

    rows = [["Theme", *PAIRS]]
    failures = 0
    exceptions = []
    for theme in themes:
        values = theme_luminances(theme / "colors.toml")
        row = [theme.name]
        for pair, (foreground, background) in PAIRS.items():
            if foreground not in values:
                row.append("-")
                continue
            low, high = sorted((values[foreground], values[background]))
            ratio = (high + 0.05) / (low + 0.05)
            marker = ""
            if ratio < MIN_CONTRAST:
                reason = allowed.get((theme.name, pair))
                if reason is None:
                    marker = "!"
                    failures += 1
                else:
                    marker = "*"
                    exceptions.append(f"{theme.name} {pair}: {reason}")
            row.append(f"{ratio:.3f}{marker}")
        rows.append(row)

    widths = [max(map(len, column)) for column in zip(*rows)]
    for name, *ratios in rows:
        columns = "  ".join(
            f"{ratio:>{width}}" for ratio, width in zip(ratios, widths[1:])
        )
        print(f"{name:<{widths[0]}}  {columns}")
    print()
    print("Selection reverses the terminal defaults. Reversed ANSI colours have the same ratios.")
    print("The help line uses the terminal's dim rendering of the default foreground.")
    print("Bright columns cover terminals that render bold text with bright ANSI colours.")
    print(f"! below {MIN_CONTRAST:.1f}   * allowed   - optional colour absent")
    for exception in exceptions:
        print(exception)
    return int(failures > 0)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "themes", type=Path, nargs="?", default=Path("/usr/share/omarchy/themes"),
        help="directory containing theme folders (default: %(default)s)",
    )
    args = parser.parse_args()
    try:
        allowed = load_allowlist(Path(__file__).with_name("palette_allow.txt"))
        return check(args.themes, allowed)
    except (OSError, ValueError) as error:
        print(error, file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
