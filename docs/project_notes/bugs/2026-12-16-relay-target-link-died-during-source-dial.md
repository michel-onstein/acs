# 2026-12-16 — A two-host copy lost its target's link while the source host was being dialled

`cp_remote::a_copy_between_two_fresh_hosts_installs_both` failed once in `scripts/verify.sh` on a loaded macOS
machine (acs-f927). Not the cause acs-pib0 found (a suite started with `&` inheriting `SIGINT` ignored): this test
signals nothing. The relay (`src/cp/relay.rs`) dials the target host's receiver first, then the source host's
sender, and nothing served the receiver's link while the second dial blocked. The receiver's end pings after
`ACS_PING_MS` and gives up after `ACS_DEAD_MS` (10 s) unanswered, so a source that took longer than that to come up
— here an install of a 6 MB debug build, checksum and all, on a busy machine — closed the target's link, and the
copy failed with "two: the link closed before the copy finished". Reproduced every time, under no load, with the
test run as is under `ACS_DEAD_MS=800`. A real copy hit it too: a source host whose password took more than ten
seconds to type.

Fix: the receiver's `HELLO` is held back until the sender is up, and the relay's liveness of the receiver's link
starts then. `acs _cp` reads for its `HELLO` with no deadline and starts its liveness only after it, so nothing on
the target's end is waiting to be answered while the source dials. Dialling the sender on a thread while the relay
kept the receiver's link alive was tried first: it worked, but cost 5.9 KB of x86_64 slim and took the complete
build 3.6 KB over the size budget; holding back the `HELLO` costs next to nothing. Regression test:
`cp_remote::a_slow_source_host_does_not_cost_the_target_its_link` (a source 2 s slow to dial, `ACS_DEAD_MS=1000`),
which fails without the fix.

Prevention: a link that is up must be served while anything else blocks; a dial is a block of unbounded length.
