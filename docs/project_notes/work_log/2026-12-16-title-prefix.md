# 2026-12-16 — Window titles can carry a configurable prefix (acs-1ncw)

A new setting, `title_prefix`, puts a string such as `"{alias}: "` in front of every window title the program
sets with `OSC 0` or `OSC 2`, so a window says which host it is on. It is set globally, on an alias or on one of
its hosts (the most specific winning, as `persist` goes), with `ACS_TITLE_PREFIX` over all; `none` turns off one
set higher up and is the default. Placeholders: `{alias}` (the host when there is no alias), `{host}`, `{user}`,
`{session}`.

- The prefix is streamed: `ModeObserver::observe_until` stops right after the `ESC ] 0 ;` or `ESC ] 2 ;`, and
  `client::write_frame` writes the prefix there. Nothing is buffered, so a title split across frames is
  prefixed the same; the bell and notes still wait for a boundary.
- The title acs sets again after an outage, the outage title and the neutral `acs: <host>` carry the prefix;
  the remembered program title does not.
- `acs config set|get|show`, `host set` and `host add --title-prefix` take it; unknown placeholders, empty
  values and control characters are refused with the line.
- DESIGN §5.4 and §7.2 and the README describe it.
- Tests: `modes::tests::observe_until_stops_where_a_title_opens`,
  `client::tests::a_title_prefix_goes_in_front_of_every_title`, `title::tests`,
  `config::tests::title_prefix_at_every_level_none_and_placeholders`,
  `config_cmd::tests::title_prefix_is_set_checked_and_written_on_every_level`.
