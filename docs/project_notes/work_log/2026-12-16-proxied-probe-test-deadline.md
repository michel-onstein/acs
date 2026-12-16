# 2026-12-16 — The proxied-host probe test no longer flakes

`alias::tests::a_host_behind_a_proxy_is_pinged_instead` now sets `reachability_timeout: 5s` instead of running on
the default 500ms, which a loaded host's fake `ssh -G` could outrun (acs-22hd). Test-only change; see the bug log.
