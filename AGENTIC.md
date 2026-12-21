# AGENTIC.md

How agent sessions work alongside each other in this repository: the tools they navigate code with and the mail they
coordinate through. The repository's guidance file — `AGENTS.md`, or `CLAUDE.md` where there is no `AGENTS.md` —
imports this file with `@AGENTIC.md`, so every session loads it with the rules.

This file is shared tooling: every repository holds the same copy, kept in step by `/sync-conventions`.
**Change it in qjam/project-template first, then port it.** What is this repository's own — its Agent Mail project
key and its hot files — lives in the guidance file's "Agent sessions" section, never here.

## Code navigation: Serena

**Read, navigate and edit code through [Serena](https://github.com/oraios/serena)** (`.mcp.json`;
`uv tool install serena-agent`).

- **Call `mcp__serena__initial_instructions` before the first code task of a session**; it gives the session id every
  `mcp__serena__serena_repl` call needs. Then use `s.lsp.get_symbols_overview`, `find_symbol` and
  `find_referencing_symbols` rather than reading code files whole, and `s.edit.replace_symbol_body` or
  `replace_content` rather than line edits. Grep is for discovery only. Docs, configs, logs and checks stay on the
  agent's own tools; run checks through Bash, never `s.shell`, so the guard hooks apply.
- **Serena's project is the checkout the session was launched in.** In a worktree entered mid-session, or a subagent
  with `isolation: "worktree"`, use it read-only for navigation and edit the worktree's files with the agent's tools.
- **Every subagent prompt that touches code says**: "Call `mcp__serena__initial_instructions` first and use Serena's
  symbol tools to read and navigate code; grep only for discovery."
- `serena-hooks` (`.claude/settings.json`) deny a third grep or code-file read in a row with a reminder to use the
  symbol tools. Where `serena` is not installed the hooks do nothing; install it rather than work around them.

## Agent Mail

Sessions on several hosts work this repository at once, each in its own worktree. Agent Mail lets them see
each other: an inbox per session, a thread per bead, and **advisory reservations** on the paths a session is about to
edit, so two worktrees stop changing the same hot file and colliding at merge time. It is the `agent-mail` MCP server
at `agentmail.internal.q-jam.nl` (the network repository's `docs/AGENT_MAIL.md`); its tools are deferred, so load
them first with `ToolSearch` `select:mcp__agent-mail__macro_start_session,
mcp__agent-mail__file_reservation_paths,mcp__agent-mail__release_file_reservations,mcp__agent-mail__send_message`.
Worktrees stay: reservations sit on top of the worktree rule, never instead of it.

- **The project key is the `origin` remote's path**, without its host and `.git` (`/qjam/pl1` for
  `git.internal.q-jam.nl/qjam/pl1.git`), never the working directory: every host and worktree then shares one
  project. The guidance file names it. Paths and globs are relative to the repository root (`scripts/lib/**`).
- **Session start**: `macro_start_session(human_key=<key>, program="claude-code", model=<yours>,
  task_description=<the bead or task>)`. It registers a fresh name (`VioletPuma`) and a `registration_token`, and
  returns the inbox: read it, and answer what is addressed to you before starting. Pass the token as `sender_token`
  on every send, so the message shows as verified; never write it into a file or a PR. An `implement-beads` run
  registers once, in the session that drives the batch; its pass subagents do not register.
- **Read the inbox again at every checkpoint**, not only at session start: before starting each bead, before
  landing, after a reservation conflict, and before renewing a reservation (`fetch_inbox`). Agent Mail has no push:
  a message waits until its recipient asks. Where the global inbox hook (`~/.claude/agent-mail-inbox-hook.py`) is
  installed, it adds unread mail to the session's context as it arrives; answer it then, not at the next checkpoint.
- **A request to release a reservation you hold is answered**: release it, or reply in its thread with when you
  will. Silence leaves the asker waiting out the TTL.
- **Before editing, reserve**: `file_reservation_paths(project_key=<key>, agent_name=<yours>, paths=[…],
  ttl_seconds=3600, exclusive=true, reason="<bead id>")`, the narrowest globs that cover the change. A conflict names
  the holder: message them in their bead's thread, or take another bead. Never edit through a conflict. Who holds a
  bead stays the beads' own check (the guidance file's); reservations are about files.
- **Hot files are reserved even for a one-line change**, from just before the edit until the PR lands: the guidance
  file (its document index above all), `AGENTIC.md`, the decision records (two sessions minting the same ADR number),
  the key facts, and the ones the guidance file lists as this repository's own. They are its most changed files.
- **Announce and report in the bead's thread**: `send_message(…, to=["project:<key>"], thread_id="<bead id>",
  subject="[<bead id>] Start: <bead title>")`, then hand-offs and blockers as replies in that thread. Routine progress
  stays out of it; one message to start, one when it lands or stops.
- **Renew a reservation the work outlives** (`renew_file_reservations`) and **release it when done**
  (`release_file_reservations`): once the PR has landed, or when the session stops without landing. The TTL bounds
  one that is forgotten.
- **Needing a person**: post in the bead's thread, then mention `@**michel**` in Zulip's `#ops` with the bead id as
  the topic; Agent Mail has no push. People read the mail at `https://agentmail.internal.q-jam.nl/mail/`.
- **Where the `mcp__agent-mail__*` tools are missing** (a profile with no `agent-mail` server, or the server down),
  carry on without them and say so in the PR; do not install or register the server from a pass.
- **The trial counts in the work log**: each work-log file of a session that worked a bead ends with one
  line, `Agent Mail: registered <yes|no: why>; <n> reservation conflicts.`
