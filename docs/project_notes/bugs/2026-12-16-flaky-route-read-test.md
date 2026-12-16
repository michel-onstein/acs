# 2026-12-16 — The ssh -G route test failed when the suite was busy

`ssh::tests::route_read_fails_on_a_failing_or_slow_ssh_dash_g` panicked at "an answering ssh -G" in about one
full `cargo test` run in fifteen on macOS, and so failed the gate. The test gave every `Route::read` call the same
500 ms deadline, including the ones meant to answer. Timed under the whole suite's load, the first exec of the
freshly written fake `ssh` took up to 711 ms (usually 25–50 ms), so the answering call was killed at its deadline
and read as a failed `ssh -G`. `Route::read` itself was right; only the test's deadline was too tight.

Fix: the calls that answer get a 20 s deadline they never come near; only the slow call keeps 500 ms, and its fake
now sleeps 30 s, with the elapsed bound at 10 s, so killing it at its deadline stays distinguishable from waiting.

Regression check: 40 full `cargo test --lib` runs with no failure of this test, where the unchanged test failed
once in 15.

Prevention: a test's deadline is for the call that should outlast it; a call expected to finish gets a deadline far
above how long a loaded machine takes to start a process.
