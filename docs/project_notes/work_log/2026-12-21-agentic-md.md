# 2026-12-21 — Adopt the shared AGENTIC.md from qjam/project-template

acs now carries qjam/project-template's shared `AGENTIC.md` (template commit 0854686): how agent sessions
navigate code with Serena and coordinate through Agent Mail's advisory file reservations and bead threads.
`/sync-conventions` keeps it identical across repositories.

- `AGENTIC.md` and `.mcp.json` (registers the Serena MCP server): byte-identical copies from the template.
- `.claude/settings.json` (new): enables the `serena` server and installs the three `serena-hooks` hooks,
  each a no-op where `serena-hooks` is not installed.
- `CLAUDE.md`: an "Agent sessions" section importing `@AGENTIC.md`, with the Agent Mail project key
  `/michel-onstein/acs` and acs's own hot files, picked from the last 60 days of history; a document-index row.
- `scripts/test_repo_conventions.py`: asserts CLAUDE.md imports `AGENTIC.md` and Serena is registered with
  its hooks.
