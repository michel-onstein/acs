# 2026-12-12 — Raise the size budget to 1.21 MB / 2.42 MB for tunnel_via's fix

The fix that skips a `tunnel_via` jump host which is this machine (acs-ios4) took the x86_64 Linux complete build to
2,401,320 B, 1,320 B over the 2.4 MB budget that 0.25.0 had left 112 B of. The maintainer chose to raise rather than
trim: `xtask` now enforces slim ≤ 1.21 MB and complete ≤ 2.42 MB. DESIGN goal 2 and §8.1 say so, and decision 24
records it.
