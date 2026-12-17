#!/usr/bin/env python3
# Copyright (c) 2026 Q-Jam B.V. All rights reserved.
"""Generate the ACS logo: the Prompt mark, the acs logo and every export.

Every SVG in media/logo/ and every PNG in media/logo/exports/ is written by
this script. Change the geometry here and regenerate; never edit an SVG or
PNG by hand.

    python3 media/logo/generate.py [OUT_DIR]

PNG exports need `rsvg-convert` (Homebrew: librsvg); without it only the SVGs
are written. scripts/test_logo.py checks the SVGs in the tree are this
script's output.

The logo follows the Q-Jam logo (qjam/media, brand/logo/): monoline strokes
with round caps and joins, ink lettering, one signal-teal node as the only
accent, and the Q-Jam lettering's stroke weight and x-height.
"""

import shutil
import subprocess
import sys
from math import cos, radians, sin
from pathlib import Path

HERE = Path(__file__).resolve().parent

# Q-Jam Signal Teal palette (qjam/media, brand/COLOURS.md).
INK = "#0B2027"     # chevron and lettering on light grounds
TEAL = "#0FA3A3"    # the cursor node: the only accent
SNOW = "#EEF6F6"    # chevron and lettering on dark grounds
NIGHT = "#071A1F"   # the dark ground the reverse versions are drawn for
BLACK = "#000000"
WHITE = "#FFFFFF"

# Colourways: suffix -> (strokes, node).
COLOURWAYS = {
    "": (INK, TEAL),
    "-reverse": (SNOW, TEAL),
    "-black": (BLACK, BLACK),
    "-white": (WHITE, WHITE),
}

# --- The mark: a prompt chevron with the node as its cursor ------------------
# Drawn in a 100x100 box at the Q-Jam mark's stroke (13) and node (r 10). The
# node sits on the chevron's baseline: its bottom meets the lower stroke's
# bottom edge, as a cursor sits on the line it is typed on.

MARK_W = 13
NODE_R = 10
CHEVRON = ((22, 24), (50, 50), (22, 76))
CURSOR = (77, 76 + MARK_W / 2 - NODE_R)

# --- The lettering: ">acs" and the cursor, at the "-jam" lettering's scale ----
# Stroke 7, x-height 23.5..56.5 (centre lines), as the Q-Jam lockup.

W = 7
X_TOP, BASE = 23.5, 56.5
MID = (X_TOP + BASE) / 2
BOWL = 17.1          # the a's bowl radius, as the a of "-jam"
S_RX = 11.5          # the s's half-width
L_NODE_R = 5.5       # the cursor at lettering scale
GAP = 16             # centre line to centre line between letters
LOGO_PAD = 4


def r2(v):
    return round(v, 2)


def pt(cx, cy, rx, ry, deg):
    """Point on an ellipse; 0 deg = right, 90 deg = down (SVG orientation)."""
    a = radians(deg)
    return r2(cx + rx * cos(a)), r2(cy + ry * sin(a))


def stroke(d, color, width):
    return (f'<path d="{d}" fill="none" stroke="{color}" stroke-width="{width}" '
            'stroke-linecap="round" stroke-linejoin="round"/>')


def dot(cx, cy, r, color):
    return f'<circle cx="{r2(cx)}" cy="{r2(cy)}" r="{r}" fill="{color}"/>'


def chevron(points, color, width):
    (x1, y1), (x2, y2), (x3, y3) = points
    return stroke(f"M{r2(x1)} {r2(y1)} L{r2(x2)} {r2(y2)} L{r2(x3)} {r2(y3)}", color, width)


def mark(ink, node):
    return chevron(CHEVRON, ink, MARK_W) + dot(*CURSOR, NODE_R, node)


def letter_a(x, ink):
    cx, sx = x + BOWL, x + 2 * BOWL
    return (f'<circle cx="{r2(cx)}" cy="{MID}" r="{BOWL}" fill="none" stroke="{ink}" '
            f'stroke-width="{W}"/>' + stroke(f"M{r2(sx)} {X_TOP} V{BASE}", ink, W)), sx


def letter_c(x, ink):
    cx = x + BOWL
    x1, y1 = pt(cx, MID, BOWL, BOWL, 45)
    x2, y2 = pt(cx, MID, BOWL, BOWL, 315)
    d = f"M{x1} {y1} A{BOWL} {BOWL} 0 1 1 {x2} {y2}"
    return stroke(d, ink, W), x1


def letter_s(x, ink):
    """Two stacked elliptical bowls, from the top terminal to the bottom one."""
    cx = x + S_RX
    ry = (BASE - X_TOP) / 4
    x1, y1 = pt(cx, X_TOP + ry, S_RX, ry, -35)
    x2, y2 = pt(cx, BASE - ry, S_RX, ry, 145)
    d = (f"M{x1} {y1} A{S_RX} {r2(ry)} 0 1 0 {r2(cx)} {MID} "
         f"A{S_RX} {r2(ry)} 0 1 1 {x2} {y2}")
    return stroke(d, ink, W), cx + S_RX


def logo(ink, node):
    """The chevron, acs and the cursor; returns (body, view box)."""
    # The chevron at x-height, with the mark's angle: 28 wide per 52 tall.
    width = (BASE - X_TOP) * 28 / 52
    parts = [chevron(((0, X_TOP), (width, MID), (0, BASE)), ink, W)]
    a, x = letter_a(width + GAP, ink)
    c, x = letter_c(x + GAP, ink)
    s, x = letter_s(x + GAP - 3, ink)
    cursor_x = x + 14
    parts += [a, c, s, dot(cursor_x, BASE + W / 2 - L_NODE_R, L_NODE_R, node)]
    x0, y0 = -W / 2 - LOGO_PAD, X_TOP - W / 2 - LOGO_PAD
    x1, y1 = cursor_x + L_NODE_R + LOGO_PAD, BASE + W / 2 + LOGO_PAD
    return "".join(parts), (x0, y0, x1, y1)


def svg(view, body, extra=""):
    x0, y0, x1, y1 = view
    return (f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="{r2(x0)} {r2(y0)} '
            f'{r2(x1 - x0)} {r2(y1 - y0)}" role="img"><title>ACS</title>{extra}{body}</svg>\n')


MARK_BOX = (0, 0, 100, 100)


def favicon():
    """The mark; its chevron turns snow when the browser is in dark mode."""
    style = (f"<style>.c{{stroke:{INK}}}@media (prefers-color-scheme:dark)"
             f"{{.c{{stroke:{SNOW}}}}}</style>")
    body = chevron(CHEVRON, "currentColor", MARK_W).replace(
        'stroke="currentColor"', 'class="c"') + dot(*CURSOR, NODE_R, TEAL)
    return svg(MARK_BOX, body, style)


def app_icon():
    """Full-bleed square on ink, the mark at the Q-Jam app icon's scale."""
    return svg(MARK_BOX, f'<rect width="100" height="100" fill="{INK}"/>'
               f'<g transform="translate(19 19) scale(0.62)">{mark(SNOW, TEAL)}</g>')


def svg_files():
    files = {}
    for suffix, (ink, node) in COLOURWAYS.items():
        files[f"acs-mark{suffix}.svg"] = svg(MARK_BOX, mark(ink, node))
        body, view = logo(ink, node)
        files[f"acs-lockup{suffix}.svg"] = svg(view, body)
    files["favicon.svg"] = favicon()
    files["app-icon.svg"] = app_icon()
    return files


PNGS = [
    ("app-icon.svg", "favicon-16.png", ["-w", "16"]),
    ("app-icon.svg", "favicon-32.png", ["-w", "32"]),
    ("app-icon.svg", "favicon-48.png", ["-w", "48"]),
    ("app-icon.svg", "apple-touch-icon.png", ["-w", "180"]),
    ("app-icon.svg", "icon-192.png", ["-w", "192"]),
    ("app-icon.svg", "icon-512.png", ["-w", "512"]),
    ("acs-mark.svg", "acs-mark-512.png", ["-w", "512"]),
    ("acs-lockup.svg", "acs-lockup-1200.png", ["-w", "1200"]),
    ("acs-lockup-reverse.svg", "acs-lockup-reverse-1200.png", ["-w", "1200"]),
]


def main(out=HERE):
    out = Path(out)
    out.mkdir(parents=True, exist_ok=True)
    files = svg_files()
    for name, text in files.items():
        (out / name).write_text(text)
    print(f"wrote {len(files)} SVGs")

    rsvg = shutil.which("rsvg-convert")
    if not rsvg:
        print("rsvg-convert not found: PNG exports skipped")
        return
    exports = out / "exports"
    exports.mkdir(exist_ok=True)
    for src, dst, args in PNGS:
        subprocess.run([rsvg, *args, str(out / src), "-o", str(exports / dst)], check=True)
    print(f"wrote {len(PNGS)} PNGs to exports/")


if __name__ == "__main__":
    main(*sys.argv[1:])
