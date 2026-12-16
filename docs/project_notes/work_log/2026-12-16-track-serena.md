# 2026-12-16 — Serena's project is tracked, so worktree sessions get it

Serena's MCP server picks its project from the directory a session is launched in, so a session launched in a
worktree found no `.serena/` there, and the primary checkout showed `.serena/` as untracked. As in qjam-org/pl1
(#545), `.serena/project.yml` and Serena's own `.serena/.gitignore` are now committed; that `.gitignore` keeps
`cache/` and `project.local.yml` out. Onboarding memories, when Serena writes them to `.serena/memories/`, are to be
committed too.

- `.serena/**` is exempt from markdownlint: memories are Serena's note format, not docs.
- Regression test: `scripts/test_repo_conventions.py`, run by `scripts/verify.sh`.
