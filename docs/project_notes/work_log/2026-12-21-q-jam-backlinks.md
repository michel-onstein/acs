# 2026-12-21 — Link acs to q-jam.net and its project page

Backlinks to [Q-Jam](https://q-jam.net) and the
[acs project page](https://q-jam.net/projects/acs/), for search engines and
readers:

- README: the introduction names Q-Jam and links the project page; the
  License section links Q-Jam B.V.
- Release notes (`xtask/src/package.rs`, `CREDIT`): every release ends with
  the same credit line, tested by `the_notes_end_with_the_q_jam_credit`. It
  credits the maker, so a fork's notes keep it, unlike the install URLs.
- `media/logo/README.md` links Q-Jam where it names the house style.
- `Cargo.toml` gains `homepage`.
- The GitHub repository's Website field is set to the project page.

The Homebrew formula's `homepage` stays the build's own repository, so a
fork's formula still points at the fork (docs/VERSIONING.md).
