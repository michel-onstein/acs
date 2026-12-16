# 2026-12-16 — The channel-EOF test no longer races the reap bound

`client::tests::eof_on_a_channel_is_read_from_how_ssh_exited` flaked under load (acs-cgvc): its shells had to start
and exit inside `Link::eof`'s 100ms bound. `Link::eof` now delegates to `Link::eof_within(bound)`, and the test
gives every shell that exits a 60s bound, keeping the real `REAP_BOUND` only for the case that asserts giving up.
Behaviour of the client is unchanged. Bug log: `bugs/2026-12-16-eof-test-raced-reap-bound.md`.
