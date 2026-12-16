# 2026-12-16 — The frozen-master mux test no longer flakes under load

acs-mpoc: `mux::tests::a_frozen_master_does_not_hold_the_control_call` retries with a longer deadline when its fake
ssh was killed before it ever ran, and asserts the kill only once the fake was seen frozen. Cause and numbers in the
bug log, `2026-12-16-frozen-master-test-raced-the-fake.md`.
