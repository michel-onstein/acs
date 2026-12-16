# 2026-12-16 — A proxied-host probe test flaked on the default 500ms deadline

`alias::tests::a_host_behind_a_proxy_is_pinged_instead` failed once in ten `cargo test --workspace` runs on macOS
with `Err("no host for 'j' is reachable (tried j)")` (acs-22hd). It was the only `reachability_tcp` test that set no
`reachability_timeout`, so it ran on the default 500ms. That deadline covers the fake `ssh -G` (a `/bin/sh`
script: fork, exec, shell startup), and on a host busy with the rest of the suite the script did not answer in
time; `Route::read` then gave nothing, and the host counted as unreachable. The same cause as acs-ryz for the ping
tests.

Fix: the test sets `reachability_timeout: 5s`, as its neighbours do. Nothing waits it out: the fake answers in
milliseconds when the host is not loaded.

Prevention: a test that spawns a process inside a reachability deadline sets a generous one; only the tests that
assert the deadline is enforced (`ssh_g_shares_the_deadline`, `ping_is_killed_at_the_deadline`) keep a short one.

Regression test: the test itself, looped 50 times alone and through 10 runs of `cargo test --lib`, without a failure.
