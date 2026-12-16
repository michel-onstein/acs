# 2026-12-16 — IDLE counts only typing

`acs list` and the session menu's IDLE column is now the time since someone last typed into the session. The
command's output and attaches no longer reset it, so a detached session running a program that keeps redrawing (an
agent's TUI, `top`) shows how long it has been unattended instead of `0s`. DESIGN §4.2's `--list` paragraph and the
README's menu section say so. Bug log: `2026-12-16-idle-reset-by-output.md`. Test: `idle_counts_only_typing` in
`tests/master.rs`.
