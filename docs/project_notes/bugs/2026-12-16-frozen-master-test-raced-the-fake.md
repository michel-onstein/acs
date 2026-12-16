# 2026-12-16 — The frozen-master test raced its own fake ssh

`mux::tests::a_frozen_master_does_not_hold_the_control_call` failed now and then on macOS with `NotFound` reading
its pidfile (acs-mpoc). The fake ssh writes its pid and then freezes; the test gives `control_within` 300 ms. On a
loaded machine the shell had not run its first line by the deadline, so `control_within` killed it, correctly,
before it wrote the pid, and the test then read a file that was never created. Reproduced in 36 of 60 parallel runs
under CPU load. `control_within` itself was right throughout.

Fix (test only): a round in which the fake never started proves nothing, so the test runs again with a longer
deadline (300 ms, 1 s, 3 s, 9 s) until it sees the pid, and only then asserts the kill. The pid is written to a
temporary name and moved into place, so a pidfile that exists is never empty.

Prevention: a test whose fake child must reach a state before a deadline should confirm it got there, not assume
it. Checked: 0 of 60 under the same load, 0 of 100 idle.
