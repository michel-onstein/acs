# 2026-12-17 — The session menu was skipped when the host needed an install

Reported as: "sometimes when the origin host of acs dies, running acs to the destination host again
automatically opens an existing session without showing the menu".

A plain `acs <host>` (and `acs list <host>` in a terminal) asks the host for its sessions over
`_proxy --pick`. When the host had no acs of the client's exact version it answered `ACS-NEED`, and
`pick::choose` gave up on the menu: it set the target to the default name (`main`) and left the install
to the session call, which ran `--session main --mode attach-or-create`. The socket directory belongs
to the user, not to an acs version, so a `main` left detached by an older acs was attached at once, with
no menu. One left attached by a dead client of the same identity was taken over instead. A dead origin
makes this likely: the user comes back from another machine, or from the same one after an upgrade,
both with a different acs version. By then the master has given up on the dead link (10 s), so `main`
is detached.

Fix: `open_pick` installs over the pick connection itself, as the session and copy dials already do
(acs-6k2): the installing prelude, `ready_or_install`, and the eager `HELLO` sent again after the
install. The list and the menu then follow as on any host. The every-host menu's short call that ends
a session does not install.

Regression tests, in `tests/menu.rs`, both fail on the old code with `main` attached straight after
the install:

- `a_session_left_by_another_acs_version_is_offered_after_the_install`
- `acs_list_of_one_host_installs_and_then_shows_its_menu`
