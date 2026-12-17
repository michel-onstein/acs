#!/usr/bin/env python3
# Copyright (c) 2026 Q-Jam B.V. All rights reserved.
"""Generate the ACS logo proposal SVGs and their preview page.

Every file under media/logo/proposals/ is written by this script; change the
geometry here and re-run rather than editing the SVGs by hand.

    python3 media/logo/proposals/generate.py

The proposals follow the Q-Jam logo (qjam/media, brand/logo/): a monoline
drawing with round caps, ink strokes, and one signal-teal node as the only
accent. Each concept gets:

  mark.svg             the symbol alone, 100x100, light grounds
  mark-reverse.svg     the symbol alone, for Night
  app-icon.svg         full-bleed square on ink
  lockup.svg           the logo, light grounds
  lockup-reverse.svg   the logo, for Night

and preview.html shows all five side by side.
"""

from math import cos, radians, sin
from pathlib import Path

OUT = Path(__file__).resolve().parent

# Q-Jam Signal Teal palette (qjam/media brand/COLOURS.md).
INK = "#0B2027"
TEAL = "#0FA3A3"
SNOW = "#EEF6F6"
NIGHT = "#071A1F"
WHITE = "#FFFFFF"

MARK_W = 13  # mark stroke in a 100x100 box, as the Q-Jam mark
NODE_R = 10  # mark node radius, as the Q-Jam mark

# Lettering, as the Q-Jam lockup's "-jam": stroke 7, x-height 23.5..56.5.
W = 7
X_TOP, BASE = 23.5, 56.5
MID = (X_TOP + BASE) / 2
CAP_TOP = 12.0
LNODE_R = 5.5  # lettering-scale node


def r2(v):
    return round(v, 2)


def pt(cx, cy, rx, ry, deg):
    """Point on an ellipse; 0 deg = right, 90 deg = down (SVG orientation)."""
    a = radians(deg)
    return r2(cx + rx * cos(a)), r2(cy + ry * sin(a))


def arc(cx, cy, r, start, end):
    """Clockwise circular arc from angle start to end (end > start)."""
    x1, y1 = pt(cx, cy, r, r, start)
    x2, y2 = pt(cx, cy, r, r, end)
    large = 1 if (end - start) % 360 > 180 else 0
    return f"M{x1} {y1} A{r} {r} 0 {large} 1 {x2} {y2}"


def stroke(d, color, width):
    return (f'<path d="{d}" fill="none" stroke="{color}" stroke-width="{width}" '
            'stroke-linecap="round" stroke-linejoin="round"/>')


def ring(cx, cy, r, color, width):
    return (f'<circle cx="{r2(cx)}" cy="{r2(cy)}" r="{r}" fill="none" '
            f'stroke="{color}" stroke-width="{width}"/>')


def dot(cx, cy, r, color):
    return f'<circle cx="{r2(cx)}" cy="{r2(cy)}" r="{r}" fill="{color}"/>'


def s_path(cx, top, bottom, rx, end=145.0):
    """A monoline s/S: two stacked elliptical bowls, top terminal upper right.

    The stroke runs from the top terminal, over the top bowl to the waist, then
    clockwise round the bottom bowl to `end` degrees on it.
    """
    ry = (bottom - top) / 4
    tcy, bcy, waist = top + ry, bottom - ry, (top + bottom) / 2
    x1, y1 = pt(cx, tcy, rx, ry, -35)
    x2, y2 = pt(cx, bcy, rx, ry, end)
    sweep_bottom = (end - 270) % 360
    large = 1 if sweep_bottom > 180 else 0
    return (f"M{x1} {y1} A{rx} {r2(ry)} 0 1 0 {r2(cx)} {r2(waist)} "
            f"A{rx} {r2(ry)} 0 {large} 1 {x2} {y2}"), (cx, bcy, rx, ry)


# --- Lowercase letters at lettering scale ----------------------------------
# Each takes the left x and colours and returns (svg, right x).

BOWL = 17.1  # as the a of "-jam"


def l_a(x, ink, accent, tail=False):
    cx = x + BOWL
    sx = cx + BOWL
    if tail:
        body = (ring(cx, MID, BOWL, ink, W) + stroke(f"M{r2(sx)} {X_TOP} V50", ink, W)
                + dot(sx + 7.5, 62.5, LNODE_R, accent))
        return body, sx + 7.5 + LNODE_R
    return ring(cx, MID, BOWL, ink, W) + stroke(f"M{r2(sx)} {X_TOP} V{BASE}", ink, W), sx


def l_c(x, ink, accent, node=False):
    cx = x + BOWL
    if node:
        body = (stroke(arc(cx, MID, BOWL, 52, 308), ink, W)
                + dot(cx + BOWL, MID, LNODE_R, accent))
        return body, cx + BOWL + LNODE_R
    return stroke(arc(cx, MID, BOWL, 45, 315), ink, W), cx + BOWL * cos(radians(45))


def l_s(x, ink, accent, tail=False):
    rx = 11.5
    cx = x + rx
    if tail:
        d, (bx, by, erx, ery) = s_path(cx, X_TOP, BASE, rx, end=75)
        return stroke(d, ink, W) + dot(*pt(bx, by, erx, ery, 150), LNODE_R, accent), cx + rx
    d, _ = s_path(cx, X_TOP, BASE, rx)
    return stroke(d, ink, W), cx + rx


# --- Capitals at lettering scale --------------------------------------------

def c_a(x, ink):
    h = BASE - CAP_TOP
    half = 18.5
    bar_y = 42.0
    inset = half * (BASE - bar_y) / h
    return (stroke(f"M{x} {BASE} L{r2(x + half)} {CAP_TOP} L{r2(x + 2 * half)} {BASE}", ink, W)
            + stroke(f"M{r2(x + inset + 1)} {bar_y} H{r2(x + 2 * half - inset - 1)}", ink, W)), x + 2 * half


def c_c(x, ink):
    r = (BASE - CAP_TOP) / 2
    cx = x + r
    return stroke(arc(cx, (BASE + CAP_TOP) / 2, r, 45, 315), ink, W), cx + r * cos(radians(45))


def c_s(x, ink):
    rx = 15.5
    d, _ = s_path(x + rx, CAP_TOP, BASE, rx)
    return stroke(d, ink, W), x + 2 * rx


# --- Concepts --------------------------------------------------------------
# mark(ink, accent) draws in a 100x100 box at MARK_W;
# lockup(ink, accent) returns (svg, (x0, y0, x1, y1)) in lettering units.

def tail_mark(ink, accent):
    """The a of acs, its foot broken away into the node, as the Q-Jam Q's tail."""
    return (ring(39, 46, 27, ink, MARK_W)
            + stroke("M66 19 V62", ink, MARK_W)
            + dot(80, 80, NODE_R, accent))


def tail_lockup(ink, accent):
    a, x = l_a(0, ink, accent, tail=True)
    c, x2 = l_c(x + 9, ink, accent)
    s, x3 = l_s(x2 + 13, ink, accent)
    return a + c + s, (-3.5, 16, x3 + 3.5, 68 + 0.5)


def resume_mark(ink, accent):
    """A c whose gap holds the node: the session waits where you left it."""
    return stroke(arc(48, 50, 34, 52, 308), ink, MARK_W) + dot(82, 50, NODE_R, accent)


def resume_lockup(ink, accent):
    a, x = l_a(0, ink, accent)
    c, x2 = l_c(x + 15, ink, accent, node=True)
    s, x3 = l_s(x2 + 11, ink, accent)
    return a + c + s, (-3.5, 16, x3 + 3.5, 64)


def prompt_mark(ink, accent):
    """A shell prompt with the node as its cursor."""
    return stroke("M22 24 L50 50 L22 76", ink, MARK_W) + dot(76, 69, NODE_R, accent)


def prompt_lockup(ink, accent):
    chevron = stroke(f"M0 {X_TOP} L15 {MID} L0 {BASE}", ink, W)
    a, x = l_a(31, ink, accent)
    c, x2 = l_c(x + 15, ink, accent)
    s, x3 = l_s(x2 + 13, ink, accent)
    cursor = dot(x3 + 14, BASE + W / 2 - LNODE_R, LNODE_R, accent)
    return chevron + a + c + s + cursor, (-3.5, 16, x3 + 14 + LNODE_R + 0.5, 64)


def hop_mark(ink, accent):
    """From here to there over one arc; the link breaks, the far end holds."""
    return (stroke(arc(48, 66, 36, 180, 318), ink, MARK_W)
            + dot(84, 66, NODE_R, accent))


def hop_lockup(ink, accent):
    # The mark at cap height, then ACS in capitals.
    scale = 0.76
    mark = f'<g transform="translate(-7.7 2.24) scale({scale})">{hop_mark(ink, accent)}</g>'
    a, x = c_a(76, ink)
    c, x2 = c_c(x + 12, ink)
    s, x3 = c_s(x2 + 14, ink)
    return mark + a + c + s, (-3.5, 4.5, x3 + 3.5, 64)


def thread_mark(ink, accent):
    """The S of shell, its tail broken away into the node."""
    d, (bx, by, rx, ry) = s_path(50, 15, 85, 24, end=80)
    return stroke(d, ink, MARK_W) + dot(*pt(bx, by, rx, ry, 165), NODE_R, accent)


def thread_lockup(ink, accent):
    a, x = l_a(0, ink, accent)
    c, x2 = l_c(x + 15, ink, accent)
    s, x3 = l_s(x2 + 15, ink, accent, tail=True)
    return a + c + s, (-3.5, 16, x3 + 3.5, 64)


CONCEPTS = [
    ("tail", "Tail", tail_mark, tail_lockup,
     "The a of acs drawn like the Q-Jam Q: its foot breaks away into the teal "
     "node. The closest kin to the parent logo."),
    ("resume", "Resume", resume_mark, resume_lockup,
     "The c opens a gap and the node sits in it, on the ring's own path: the "
     "session holds its place until you reconnect."),
    ("prompt", "Prompt", prompt_mark, prompt_lockup,
     "A shell prompt whose cursor is the teal node. Says terminal at a glance; "
     "the wordmark is typed after it."),
    ("hop", "Hop", hop_mark, hop_lockup,
     "One arc from here to there. The arc stops short and the far node stays "
     "put: the link can drop, the session cannot. With ACS in capitals."),
    ("thread", "Thread", thread_mark, thread_lockup,
     "The s of shell as one running thread, its tail broken away into the "
     "node, as the Q's is."),
]


def svg(view, body, title="ACS"):
    x0, y0, x1, y1 = view
    return (f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="{r2(x0)} {r2(y0)} '
            f'{r2(x1 - x0)} {r2(y1 - y0)}" role="img"><title>{title}</title>{body}</svg>\n')


def build(key, mark, lockup):
    files = {
        "mark.svg": svg((0, 0, 100, 100), mark(INK, TEAL)),
        "mark-reverse.svg": svg((0, 0, 100, 100), mark(SNOW, TEAL)),
        "app-icon.svg": svg((0, 0, 100, 100), f'<rect width="100" height="100" fill="{INK}"/>'
                            f'<g transform="translate(19 19) scale(0.62)">{mark(SNOW, TEAL)}</g>'),
    }
    body, view = lockup(INK, TEAL)
    files["lockup.svg"] = svg(view, body)
    body, view = lockup(SNOW, TEAL)
    files["lockup-reverse.svg"] = svg(view, body)
    folder = OUT / key
    folder.mkdir(exist_ok=True)
    for name, text in files.items():
        (folder / name).write_text(text)
    return files


def inline(text):
    return text.replace('role="img"', 'role="img" aria-hidden="true"').strip()


def preview(all_files):
    cards = []
    for key, name, _m, _l, idea in CONCEPTS:
        f = all_files[key]
        cards.append(f"""
<section class="card">
  <header><h2>{name}</h2></header>
  <p>{idea}</p>
  <div class="row">
    <div class="tile light lock">{inline(f["lockup.svg"])}</div>
    <div class="tile dark lock">{inline(f["lockup-reverse.svg"])}</div>
  </div>
  <div class="row sizes">
    <div class="tile light"><div class="m96">{inline(f["mark.svg"])}</div></div>
    <div class="tile dark"><div class="m96">{inline(f["mark-reverse.svg"])}</div></div>
    <div class="tile light small">
      <div class="m48">{inline(f["mark.svg"])}</div>
      <div class="m32">{inline(f["mark.svg"])}</div>
      <div class="m16">{inline(f["mark.svg"])}</div>
    </div>
    <div class="tile plain"><div class="m96 icon">{inline(f["app-icon.svg"])}</div></div>
  </div>
</section>""")
    return f"""<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>ACS logo proposals</title>
<meta name="claude:search" content="A comparison sheet of five logo proposals for ACS, a terminal tool, drawn in a monoline house style with one teal accent dot. Each proposal shows the logo on white and on a dark ground, the symbol alone, the symbol at favicon sizes and as an app icon. A brand identity review board.">
<style>
  :root {{ --ink:{INK}; --teal:{TEAL}; --teal-text:#0D7A7A; --surface:#F1F7F7;
          --night:{NIGHT}; --snow:{SNOW};
          font-family:"Atkinson Hyperlegible Next",system-ui,-apple-system,"Segoe UI",sans-serif; }}
  body {{ margin:0; background:var(--surface); color:var(--ink); }}
  main {{ max-width:1080px; margin:0 auto; padding:40px 24px 64px; }}
  h1 {{ font-size:31px; font-weight:700; letter-spacing:-0.015em; margin:0 0 8px; }}
  .lede {{ font-size:16px; line-height:1.55; max-width:68ch; margin:0 0 32px; }}
  .eyebrow {{ font-family:"Atkinson Hyperlegible Mono",ui-monospace,Menlo,monospace;
             font-size:12px; font-weight:500; letter-spacing:.06em; text-transform:uppercase;
             color:var(--teal-text); margin:0 0 8px; }}
  .card {{ background:#fff; border-radius:16px; padding:24px; margin-bottom:24px;
          box-shadow:0 1px 0 rgba(11,32,39,.06); }}
  .card header {{ display:flex; align-items:baseline; gap:12px; }}
  .num {{ font-family:"Atkinson Hyperlegible Mono",ui-monospace,Menlo,monospace;
         font-size:13px; color:var(--teal-text); }}
  h2 {{ font-size:25px; margin:0; }}
  .card p {{ margin:6px 0 18px; line-height:1.55; max-width:70ch; }}
  .row {{ display:grid; grid-template-columns:1fr 1fr; gap:12px; margin-bottom:12px; }}
  .row.sizes {{ grid-template-columns:repeat(4,1fr); margin-bottom:0; }}
  .tile {{ border-radius:12px; display:flex; align-items:center; justify-content:center;
          gap:20px; min-height:132px; }}
  .tile.light {{ background:#fff; border:1px solid #DDE9E9; }}
  .tile.dark {{ background:var(--night); }}
  .tile.plain {{ background:var(--surface); }}
  .lock {{ min-height:150px; padding:24px; }}
  .lock svg {{ height:72px; width:auto; max-width:100%; }}
  .m96 svg {{ width:96px; height:96px; display:block; }}
  .m48 svg {{ width:48px; height:48px; display:block; }}
  .m32 svg {{ width:32px; height:32px; display:block; }}
  .m16 svg {{ width:16px; height:16px; display:block; }}
  .icon svg {{ border-radius:22px; }}
  @media (max-width:720px) {{ .row, .row.sizes {{ grid-template-columns:1fr 1fr; }} }}
</style>
</head>
<body>
<main>
  <h1>Five logo proposals for ACS</h1>
  <p class="lede">Drawn in the Q-Jam house style: monoline strokes with round caps,
  ink on white, and a single signal-teal node as the only accent. Each shows the
  logo on white and on Night, the mark alone, the mark at 48, 32 and 16 px, and an
  app icon.</p>
  {"".join(cards)}
</main>
</body>
</html>
"""


def main():
    all_files = {}
    for key, _name, mark, lockup, _idea in CONCEPTS:
        all_files[key] = build(key, mark, lockup)
    (OUT / "preview.html").write_text(preview(all_files))


if __name__ == "__main__":
    main()
