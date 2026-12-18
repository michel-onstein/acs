# 2026-12-17 — The session menu comes up after a remote install

`acs <host>` and `acs list <host>` in a terminal now install acs on the pick connection when the host
lacks the client's version, then show the host's sessions in the menu. Before, they attached the default
session by name, skipping the menu even when a session an older acs left was detached there. See the
bug log entry of the same date.

- `src/pick.rs`: `open_pick` takes `install`; `choose` sets it, the every-host menu's end-a-session
  call does not. A new `Failure::Install` carries the install's message and exit status.
- `docs/DESIGN.md` §4.4: the pick installs, then lists.
- Also: `src/config_cmd.rs` takes clippy 1.100's `question_mark` suggestion.
