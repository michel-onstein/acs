# 2026-12-16 — The ssh -G route test no longer fails on a busy machine (acs-undu)

`route_read_fails_on_a_failing_or_slow_ssh_dash_g` in `src/ssh.rs` gave its answering calls the same 500 ms
deadline as its slow one, which the first exec of a just-written script outlasts under the full suite's load. Only
the slow call keeps a tight deadline now. Bug log: `bugs/2026-12-16-flaky-route-read-test.md`.
