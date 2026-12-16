# 2026-12-16 — The restarted-session test waits for the clear instead of racing it

`reconnect::modes_of_a_restarted_session_are_reset` now waits for the clear after the "the session was restarted"
note before checking the mode resets, instead of reading the output the moment the note appears; the two are
separate writes (acs-zqbm). Bug log:
[2026-12-16-restarted-session-test-read-before-the-clear.md](../bugs/2026-12-16-restarted-session-test-read-before-the-clear.md).
