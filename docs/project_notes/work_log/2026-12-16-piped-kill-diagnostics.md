# 2026-12-16 — Diagnostics for the flaky piped-signal test

acs-c5gp (`a_signal_to_a_piped_acs_ends_the_command` timing out about one run in four under `scripts/verify.sh` on
macOS) could not be reproduced: more than 200 runs passed, alone, eight and twelve side by side, under full CPU load,
in ten full `cargo test --workspace` runs and with every test binary running at once. The original failure (found
in an old session transcript) was `tests/exec.rs:259: acs did not exit; stderr:` with stderr empty. Reading the path
end to end did not turn up a cause either: the client's signal self-pipe and `EINTR` handling, the master's KILL,
process-group SIGHUP and pipe-EOF handling, the proxy relay and the client's EXIT and shutdown paths all hold.

So the test now runs the client with `-v` and the master with its log on, and `Piped::wait` and
`a_closed_stdout_ends_the_command` (which once failed the same way) put the master log in their failure messages. The
next failure says which hop the KILL stopped at. New test: `a_signal_while_the_link_is_down_ends_the_command_after_the_redial`
in `tests/exec.rs`, a signal that arrives while the link is being redialled. The bead stays open.
