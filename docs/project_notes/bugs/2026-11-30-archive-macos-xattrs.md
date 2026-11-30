# 2026-11-30 — Release archives carried macOS xattrs, so GNU tar warned on every Linux upgrade

Upgrading 0.20.0 to 0.24.1 on a Linux host printed `tar: Ignoring unknown extended header keyword
'LIBARCHIVE.xattr.com.apple.provenance'` three times (the directory, `acs`, `README.md`). Harmless, but it read as
a failure on every `acs upgrade` and `install.sh` run.

Cause: `cargo xtask package` runs bsdtar on macOS, which stores extended attributes as `LIBARCHIVE.xattr.*` pax
records, and recent macOS sets `com.apple.provenance` on every file. `COPYFILE_DISABLE=1` only stops `._` files.
The packaging `tar` now takes `--no-xattrs`. The extract side is unchanged on purpose: GNU-only warning switches
would hide the cause. Archives already published keep warning; the next release is clean.

Regression test: `archive_headers_carry_no_xattr_records` in `xtask/src/package.rs`, which sets an xattr on the
staged file and directory (macOS) and asserts no `LIBARCHIVE.xattr.` in the decompressed archive.
