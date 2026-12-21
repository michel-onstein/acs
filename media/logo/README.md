# ACS logo

**Status:** Current. The Prompt direction, chosen from
[round 1](proposals/README.md) on 2026-12-17.

The mark is a shell prompt, `>`, whose cursor is a signal-teal node sitting
on the line it is typed on. The logo is the prompt with `acs` typed after it
and the cursor at the end: `>acs.` with the dot in teal. It is drawn in the
house style of the [Q-Jam](https://q-jam.net) logo (qjam/media, `brand/logo/`): monoline strokes
with round caps and joins, at the Q-Jam lettering's stroke weight and
x-height, with one teal node as the only accent.

## Files

Every file here is written by [`generate.py`](generate.py). Change the
geometry there and regenerate; never edit an SVG or PNG by hand.
`scripts/test_logo.py`, in the gate, fails when an SVG is not the script's
output.

```bash
python3 media/logo/generate.py   # PNG exports need rsvg-convert (librsvg)
```

| File | Use |
| --- | --- |
| `acs-lockup.svg` | The logo, `>acs.`, on light grounds |
| `acs-mark.svg` | The mark alone, `>.`, for square and small spaces |
| `favicon.svg` | Browser tab icon; the chevron turns snow in dark mode |
| `app-icon.svg` | Full-bleed square on ink, for home screens and app stores |
| `exports/` | PNGs: favicons 16/32/48, apple-touch-icon, 192/512 icons, 512 px mark, 1200 px lockups |

The logo and mark each come in four colourways:

| Suffix | Use |
| --- | --- |
| none | Ink and teal on light grounds |
| `-reverse` | Snow and teal on dark grounds |
| `-black` | One colour, for print and engraving |
| `-white` | One colour, knocked out of photos or brand colour |

## Colours

The Q-Jam Signal Teal palette:

| Name | Hex | Role |
| --- | --- | --- |
| Ink | `#0B2027` | Chevron and lettering on light grounds |
| Signal teal | `#0FA3A3` | The cursor; the only accent |
| Snow | `#EEF6F6` | Chevron and lettering on dark grounds |
| Night | `#071A1F` | The dark ground the reverse versions are drawn for |

## Clear space and minimum size

- Keep clear space around the logo of at least its x-height (the height of
  the `a`) on every side.
- Use the logo at 64 px wide or more on screen. Below that, use the mark
  alone, which holds down to 16 px.

## Do not

- Recolour the cursor in anything other than signal teal, white or black, or
  use teal anywhere else in the logo.
- Move the cursor off the baseline or drop it: without it the prompt is only
  a chevron.
- Set `acs` in a font. The lettering is drawn, and the drawing is the logo.
- Stretch, rotate, outline or add effects.
