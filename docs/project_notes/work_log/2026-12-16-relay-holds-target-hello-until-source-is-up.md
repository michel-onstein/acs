# 2026-12-16 — A two-host acscp copy no longer loses the target's link while the source host comes up

acs-f927: `acscp h1:a h2:b` holds the target host's `HELLO` back until the source host is up, so the target's end
starts its liveness only then, and a source slower to come up than `ACS_DEAD_MS` — an install on a loaded machine,
a password — no longer closes the target's link and fails the copy. Found as a flaky `cp_remote` test; regression
test `a_slow_source_host_does_not_cost_the_target_its_link`. Cause in the bug log,
`2026-12-16-relay-target-link-died-during-source-dial.md`.
