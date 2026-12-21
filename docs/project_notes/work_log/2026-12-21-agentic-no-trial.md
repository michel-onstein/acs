# 2026-12-21 — Drop the Agent Mail trial tally from AGENTIC.md

acs takes qjam/project-template commit 65e1733's `AGENTIC.md`, which drops the last bullet, "The trial counts in the
work log": the owner decided on 2026-12-21 to keep Agent Mail (pl1's ADR-098), so work-log entries no longer end with
an `Agent Mail: registered …` line. Existing entries are left as they are. `.mcp.json` is unchanged in the template and
already matched it. Both files are byte-identical to the template.
