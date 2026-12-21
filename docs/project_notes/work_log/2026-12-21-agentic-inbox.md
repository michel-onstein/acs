# 2026-12-21 — Read the Agent Mail inbox at every checkpoint (template e94cde0)

acs takes qjam/project-template commit e94cde0's `AGENTIC.md` and `.mcp.json`. Agent Mail has no push, so a session
that read its inbox only at start missed requests sent later: `AGENTIC.md` now has sessions read it before each bead,
before landing, after a reservation conflict and before renewing, pointing at the global inbox hook
(`~/.claude/agent-mail-inbox-hook.py`), and answer a request to release a reservation. `.mcp.json` takes the
template's Biome-compatible layout (the Serena `args` on one line). Both are byte-identical to the template.
