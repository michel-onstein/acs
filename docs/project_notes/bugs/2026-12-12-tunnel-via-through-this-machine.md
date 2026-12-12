# 2026-12-12 — tunnel_via went through this machine when run on the jump host (acs-ios4)

Run on goratschin, `acs -v fellmer` (`tunnel_via: goratschin`) chose `goratschin.internal.q-jam.nl`, which resolves
to 10.80.0.101 — goratschin's own overlay address — and ran `ssh -J goratschin.internal.q-jam.nl admin@fellmer.local`.
The jump leg was an ssh back into the same machine, whose `authorized_keys` held none of the agent's keys, so it
ended with `Too many authentication failures`, `Connection closed by UNKNOWN port 65535` and acs's "the connection
closed before acs started on the remote". Even with a key accepted, the hop would have been pointless.

Fix: `alias::resolve_remembering` resolves the first jump hop's host and drops the hop when any of its addresses is
loopback or one of this machine's interface addresses; the alias is then dialled as without `tunnel_via`, its hosts
pinged from here. `-v` says `<hop> is this machine, not tunnelling through <via>`.

Regression tests: `tunnel_via_through_this_machine_dials_directly` and
`tunnel_via_drops_only_a_jump_host_that_is_this_machine` in `src/alias.rs`.
