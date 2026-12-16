# 2026-12-16 — IDLE showed 0s for detached sessions that only printed

On nathan, the menu of a new `acs nathan` listed sessions 3 and 4 as detached with IDLE `0s` and `9s`. That read
as "someone is using these", and so as connected sessions wrongly labelled detached. They were detached: no client
and no proxy was connected to either. Each ran `claude … agents`, whose screen redraws constantly, and the master
reset its idle clock on every byte of the command's output (and on every attach), so IDLE never grew.

Fix: the master's `last_input` (was `last_activity`) is reset only by keyboard input the session accepts; output and
attaches no longer touch it. IDLE now means the time since someone last typed.

Regression test: `idle_counts_only_typing` in `tests/master.rs`.
