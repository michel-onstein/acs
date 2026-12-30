# 2026-12-30 — Serena's `remind` hook is gone

`.claude/settings.json` no longer runs `serena-hooks remind`. It denied every third grep or code-file read in a row, and
it counted any Bash command with a `grep` in it, so `<command> | grep -v DEBUG` was refused and never ran. The hook has
no setting for either, so it goes rather than being tuned. The `activate` and `cleanup` hooks stay, and a test fails if
`remind` comes back.
