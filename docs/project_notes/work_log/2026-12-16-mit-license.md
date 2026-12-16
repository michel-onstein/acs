# 2026-12-16 — MIT LICENSE file

acs-7bv1: `Cargo.toml` has said `license = "MIT"` all along, but the repository had no LICENSE file, so the code was
not licensed to anyone and GitHub showed no licence. `LICENSE` now holds the standard MIT text, copyright 2026 Q-Jam
B.V. (the holder confirmed by the owner). The README has a License section. Every release archive carries the LICENSE
beside the binary and the README: `cargo xtask package --license FILE`, which `scripts/release-binaries.sh` passes.
VERSIONING's list of assets says so too. Tests: `the_readme_and_the_license_are_staged_into_the_archive` and
`the_repository_license_is_mit` in `xtask/src/package.rs`.
