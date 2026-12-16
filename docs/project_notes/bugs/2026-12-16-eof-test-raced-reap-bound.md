# 2026-12-16 — The channel-EOF test raced the 100ms reap bound under load

`client::tests::eof_on_a_channel_is_read_from_how_ssh_exited` failed in 3 of 4 rounds with every workspace test
binary running at once (acs-cgvc): `Transport` where `Exited` was expected. The test spawns `/bin/sh -c 'exit 1'`
and calls `Link::eof` at once, without waiting for EOF on the pipe as the client does. `Link::eof` waits at most
`REAP_BOUND` (100ms) for the child to exit; on a loaded host the shell had not even started and exited by then, so
the wait ran out and the ending read as the connection's.

Fix: `Link::eof` is `eof_within(REAP_BOUND)`, and the test calls `eof_within` with a bound of 60s for every shell
that exits — the wait ends at the exit, so it costs nothing — and keeps a short bound only for the `sleep 30` case,
on which it asserts the wait lasted at least the bound (no upper limit). The 100ms stays in the client: there the
EOF has already been read, so the mux client is exiting, not starting.

Prevention: a test of a bounded wait passes the bound in, generous wherever the outcome is what is asserted; only
the case that asserts giving up uses the real bound, and asserts a floor, not a ceiling.

Regression test: the test itself, 320 runs (eight at a time) with every CPU saturated three times over, without a
failure.
