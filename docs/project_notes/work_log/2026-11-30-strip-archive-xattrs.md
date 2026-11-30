# 2026-11-30 — Release archives are packed with --no-xattrs (acs-sill)

`cargo xtask package` now builds each archive through `tar_gz`, which passes `--no-xattrs` to `tar`, so the
archives carry no `LIBARCHIVE.xattr.*` pax records and GNU tar extracts them without warnings. A unit test packs a
staged file carrying an xattr and checks the archive headers. Bug log:
[archive-macos-xattrs](../bugs/2026-11-30-archive-macos-xattrs.md).
