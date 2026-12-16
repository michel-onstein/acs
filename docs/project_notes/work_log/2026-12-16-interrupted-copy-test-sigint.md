# 2026-12-16 — The interrupted-copy acscp test no longer hangs when its suite runs in the background

acs-pib0: `cp_remote::an_interrupted_copy_is_finished_by_the_next_run` resets `SIGINT` to its default in the copy it
interrupts, so a test binary started with `&` — which inherits `SIGINT` ignored — no longer leaves the copy running
for the 600 s dead interval. Not a load problem and not an acscp bug; cause in the bug log,
`2026-12-16-interrupted-copy-test-inherited-ignored-sigint.md`.
