# 2026-12-16 — The restarted-session test read the output before the clear arrived

`reconnect::modes_of_a_restarted_session_are_reset` failed once in `scripts/verify.sh` on macOS with `no clear`
(acs-zqbm); the rerun passed. On a Fresh attach the client writes the note "the session was restarted" and then,
in a second write, the leave sequence (the mode resets) and the clear. The test waited for the note and read the
output at once, so on a loaded host it could read between the two writes. The client was right; the test raced it.

Reproduced by putting a 300ms sleep between the two writes: the test then failed every time with `no clear`.

Fix: after the note, the test waits for the clear (`wait_for` searches only past the note) before reading the
output. The resets share the clear's write, so they are there too.

Prevention: a test that asserts on bytes the client writes after a note waits for those bytes, not for the note.

Regression test: the test itself, which passes with the 300ms sleep in place, and 40 runs in a row alone under four
busy-looping processes without a failure.
