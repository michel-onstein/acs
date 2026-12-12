# 2026-12-12 — tunnel_via: reach an alias's hosts through another alias (acs-s9hl)

An alias may now name another alias in `tunnel_via`. `acs fellmer` resolves the jump alias first, exactly as `acs
goratschin` would (pings, `prefer`, `local_networks`, `reachability_tcp`, the remembered entry), then dials fellmer's
first host in rank through the chosen jump host as `ssh -J`. The tunnelled alias's own hosts are not pinged, since a
ping from here says nothing about a host behind the jump. Chains (`-J a,b`) work. A `tunnel_via` that names no alias,
or a chain that comes back round, is a configuration error naming its file and line. Both aliases are resolved again
on every redial, so a network change moves the jump (`now using <host> through <chain> (was …)`). Every ssh call gets
the `-J` through `Transport::opts`, and the mux socket is keyed on it. A `-J`, `-o ProxyJump` or `-o ProxyCommand` on
the command line wins. `acs config host set <alias> tunnel_via <alias>` sets it, and `acs config host list` shows its
hosts as `via:<alias>`.

The jump host's `identity_file` and port are not carried by `-J`, so ssh reads them from `~/.ssh/config`. A knock is
refused through the jump unless `knock.host` names a host.

DESIGN §7.2–§7.4 and the README describe it. Tests: `tunnel_via_*` and `a_jump_hop_brackets_an_ipv6_literal` in
`src/alias.rs`, `tunnel_via_names_an_alias_and_never_a_cycle` in `src/config.rs`,
`a_tunnel_via_jump_is_passed_as_dash_j_unless_the_user_names_a_proxy` in `src/ssh.rs`,
`tunnel_via_is_set_checked_and_listed` in `src/config_cmd.rs`,
`tunnel_via_dials_through_the_jump_host_and_rechooses_it_on_a_redial` in `tests/host_aliases.rs`,
`tunnel_via_naming_no_alias_or_making_a_cycle_is_not_saved` in `tests/config_cmd.rs`, and `e2e_24` over real ssh.
