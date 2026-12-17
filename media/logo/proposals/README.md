# ACS logo proposals — round 1

**Status:** Decided — Prompt was chosen on 2026-12-17 and refined into the
master logo in [`media/logo/`](../README.md). These files are kept as the
record of round 1.

Five directions for the ACS logo, drawn in the house style of the Q-Jam logo
(qjam/media, `brand/logo/`): monoline strokes with round caps, ink lettering,
and one signal-teal node as the only accent. The colours are Q-Jam's Signal
Teal palette: ink `#0B2027`, signal teal `#0FA3A3`, snow `#EEF6F6` and night
`#071A1F`. The lettering uses the Q-Jam lockup's stroke weight and x-height.

| Concept | Idea |
| --- | --- |
| [Tail](tail/) | The a of acs drawn like the Q-Jam Q: its foot breaks away into the node. The closest kin to the parent logo. |
| [Resume](resume/) | The c opens a gap and the node sits in it, on the ring's own path: the session holds its place until you reconnect. |
| [Prompt](prompt/) | A shell prompt whose cursor is the node; the wordmark is typed after it. |
| [Hop](hop/) | One arc from here to there that stops short of the far node: the link can drop, the session cannot. ACS in capitals. |
| [Thread](thread/) | The s of shell as one running stroke, its tail broken away into the node. |

Open [`preview.html`](preview.html) in a browser to compare them: each
concept on white and on night, the mark alone, the mark at 48, 32 and 16 px,
and an app icon.

## Files

Each concept folder holds `mark.svg` and `mark-reverse.svg` (the symbol,
100×100), `app-icon.svg` (full-bleed square on ink), `lockup.svg` (the logo
for light grounds) and `lockup-reverse.svg` (for night).

All of them, and the preview, are written by [`generate.py`](generate.py).
Change the geometry there and regenerate rather than editing the SVGs:

```bash
python3 media/logo/proposals/generate.py
```
