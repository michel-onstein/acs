#!/usr/bin/env python3
# Copyright (c) 2026 Q-Jam B.V. All rights reserved.
"""Repository conventions that are not about any one subsystem.

Needs only Python. Run with:

  python3 scripts/test_repo_conventions.py
"""

from __future__ import annotations

import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent


class RepoConventionTests(unittest.TestCase):
    def test_serenas_project_is_tracked_and_its_cache_is_not(self) -> None:
        # A session launched in a worktree gets Serena's project (and any memories) only from git, so the root
        # .gitignore must not hide .serena/; Serena's own .serena/.gitignore keeps its cache and local overrides out.
        root_ignores = [line.strip() for line in (ROOT / ".gitignore").read_text().splitlines()]
        self.assertFalse({".serena", ".serena/", "/.serena", "/.serena/"} & set(root_ignores))
        self.assertTrue((ROOT / ".serena" / "project.yml").is_file())
        own = (ROOT / ".serena" / ".gitignore").read_text().splitlines()
        self.assertIn("/cache", own)
        self.assertIn("/project.local.yml", own)


if __name__ == "__main__":
    unittest.main()
