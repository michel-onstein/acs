#!/usr/bin/env python3
# Copyright (c) 2026 Q-Jam B.V. All rights reserved.
"""Repository conventions that are not about any one subsystem.

Needs only Python. Run with:

  python3 scripts/test_repo_conventions.py
"""

from __future__ import annotations

import json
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

    def test_claude_md_imports_agentic_md(self) -> None:
        # AGENTIC.md is shared and synced; this repository's own facts for it live in CLAUDE.md, which loads it.
        self.assertTrue((ROOT / "AGENTIC.md").is_file())
        lines = (ROOT / "CLAUDE.md").read_text().splitlines()
        self.assertIn("@AGENTIC.md", lines)
        self.assertRegex("\n".join(lines), r"Agent Mail project key is `/[^/`]+/acs`")

    def test_serena_is_registered_and_its_hooks_installed(self) -> None:
        # AGENTIC.md tells every session to use Serena: the server and its hooks must be there for that to hold.
        server = json.loads((ROOT / ".mcp.json").read_text())["mcpServers"]["serena"]
        self.assertEqual(server["command"], "serena")
        settings = json.loads((ROOT / ".claude" / "settings.json").read_text())
        self.assertIn("serena", settings["enabledMcpjsonServers"])
        for event, verb in (("SessionStart", "activate"), ("SessionEnd", "cleanup")):
            commands = [hook["command"] for group in settings["hooks"][event] for hook in group["hooks"]]
            with self.subTest(event=event):
                self.assertTrue(any(f"serena-hooks {verb} " in command for command in commands), commands)
        # `remind` counts any Bash command holding a grep, an output filter too, and denies the third in a row.
        self.assertNotIn("serena-hooks remind", json.dumps(settings))


if __name__ == "__main__":
    unittest.main()
