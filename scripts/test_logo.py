#!/usr/bin/env python3
# Copyright (c) 2026 Q-Jam B.V. All rights reserved.
"""The ACS logo files are media/logo/generate.py's output, and keep its rules.

Needs only Python. Run with:

  python3 scripts/test_logo.py
"""

from __future__ import annotations

import importlib.util
import re
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
LOGO = ROOT / "media" / "logo"

spec = importlib.util.spec_from_file_location("acs_logo", LOGO / "generate.py")
gen = importlib.util.module_from_spec(spec)
spec.loader.exec_module(gen)


class LogoTests(unittest.TestCase):
    def test_svgs_in_the_tree_are_the_generators_output(self) -> None:
        # A hand edit to an SVG is lost at the next regeneration, so it must not land.
        for name, text in gen.svg_files().items():
            with self.subTest(name=name):
                self.assertEqual((LOGO / name).read_text(), text,
                                 f"{name} differs: run python3 media/logo/generate.py")

    def test_every_colourway_has_a_mark_and_a_lockup(self) -> None:
        names = set(gen.svg_files())
        for suffix in ("", "-reverse", "-black", "-white"):
            self.assertIn(f"acs-mark{suffix}.svg", names)
            self.assertIn(f"acs-lockup{suffix}.svg", names)
        self.assertTrue({"favicon.svg", "app-icon.svg"} <= names)

    def test_teal_is_only_ever_the_cursor(self) -> None:
        # The node is the logo's only accent: teal never strokes the chevron or the lettering.
        for name, text in gen.svg_files().items():
            with self.subTest(name=name):
                self.assertNotIn(f'stroke="{gen.TEAL}"', text)
                fills = re.findall(rf'<circle [^>]*fill="{gen.TEAL}"', text)
                self.assertLessEqual(len(fills), 1)

    def test_one_colour_versions_use_one_colour(self) -> None:
        for suffix, colour in (("-black", gen.BLACK), ("-white", gen.WHITE)):
            for kind in ("mark", "lockup"):
                text = gen.svg_files()[f"acs-{kind}{suffix}.svg"]
                colours = set(re.findall(r'(?:stroke|fill)="(#[0-9A-Fa-f]{6})"', text))
                self.assertEqual(colours, {colour}, f"acs-{kind}{suffix}.svg")

    def test_cursor_sits_on_the_chevrons_baseline(self) -> None:
        # The cursor's bottom meets the bottom edge of the chevron's lower stroke.
        _, bottom_y = gen.CHEVRON[2]
        self.assertAlmostEqual(gen.CURSOR[1] + gen.NODE_R, bottom_y + gen.MARK_W / 2)

    def test_mark_stays_inside_its_box(self) -> None:
        xs = [x for x, _ in gen.CHEVRON]
        ys = [y for _, y in gen.CHEVRON]
        half = gen.MARK_W / 2
        self.assertGreaterEqual(min(xs) - half, 0)
        self.assertGreaterEqual(min(ys) - half, 0)
        self.assertLessEqual(max(ys) + half, 100)
        self.assertLessEqual(gen.CURSOR[0] + gen.NODE_R, 100)


if __name__ == "__main__":
    unittest.main()
