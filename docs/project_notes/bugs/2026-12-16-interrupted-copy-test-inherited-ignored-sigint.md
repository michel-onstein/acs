# 2026-12-16 — The interrupted-copy test's Ctrl-C was ignored when the suite ran in the background

`cp_remote::an_interrupted_copy_is_finished_by_the_next_run` failed in every round of a run with all the workspace's
test binaries started at once, with `status.signal()` `None` where `SIGINT` was expected, and the suite then took
about 600 s (acs-pib0). It was put down to load; it was not. The rounds started each test binary with `&` from a
script, and a shell without job control starts a background command with `SIGINT` and `SIGQUIT` ignored. The test
binary passed that on to the copy it spawned, so the test's `SIGINT` did nothing: the copy, on a link the test had
stalled, ran on until its `ACS_DEAD_MS` (600 s in this test), redialled, finished and exited 0. Reproduced every
time with the binary started as `cmd &` from `bash -c`, under no load at all; never in the foreground, under any
load.

acscp itself is right: a command started with `SIGINT` ignored keeps it ignored (`nohup`, a background job), as
`scp` does, and a Ctrl-C at a terminal reaches only the foreground job anyway.

Fix (test only): the test spawns the copy it interrupts with `SIGINT` reset to its default in `pre_exec`, so its
Ctrl-C is a terminal's however the test binary was started. Regression check: the suite started with `&` from
`bash -c`, which hung before the fix, passes (5 of 5).

Prevention: a test that signals a child relying on the signal's default action resets that action in the child.
`tests/exec.rs`'s `SIGINT` tests do not need it: a piped acs installs its own handler.
