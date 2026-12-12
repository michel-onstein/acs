# 2026-12-12 — config.local.yaml overlays config.yaml (acs-o3v6)

The client now reads four files: `/etc/acs/config.yaml`, then the `config.local.yaml` beside it, then
`~/.config/acs/config.yaml`, then the `config.local.yaml` beside that, with the existing merge rules (scalars replace,
aliases merge key by key, hosts concatenate). Machine-specific settings can live outside a shared or synced
`config.yaml`. `acs config` still edits `config.yaml` by default; `--local-file` edits the overlay beside the picked
file (`--global --local-file` for the global one). `acs config path` and `show` list all four files, origins name the
overlay, and a hint for an edit in the wrong file names the flags that pick the right one. DESIGN §7.2 and §7.4,
README and `acs --help` describe it. Tests: `config_local_yaml_overlays_config_yaml` and
`each_file_is_followed_by_its_local_overlay` in `src/config.rs`, and
`local_file_edits_the_overlay_read_after_config_yaml` in `tests/config_cmd.rs`.
