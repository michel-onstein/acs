# 2026-12-12 — tunnel_via skips a jump host that is this machine (acs-ios4)

`acs fellmer` run on goratschin, the alias it tunnels through, no longer ssh's back into itself: a first jump hop
whose host resolves to loopback or one of this machine's own addresses is dropped and the alias dialled directly.
DESIGN §7.3 and the README's tunnelling section say so; the bug log has the failure.
