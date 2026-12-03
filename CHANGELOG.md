# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.3.1] - 2026-12-02

### Changed

- The Context Explorer files a Grok compaction summary under Summarized conversation, as "Compaction summary", matching Grok's own breakdown; it used to show under Conversation. Grok marks the summary by a text prefix, not a tag, so a message is moved only in a Grok session whose breakdown reports summary tokens, and only when it is a `user` message before the first user query whose content is a plain string starting with exactly `[Previous conversation summary]: `. This changes the tree in `snapshot --json` for such sessions (the node's `parentId`, `categoryId`, and `label`). Cursor chats are unchanged. `docs/grok-store-format.md` lists what was observed and what is unverified.

### Fixed

- A Grok turn that is still running no longer switches the whole timeline to one point per model call once it has made two or more calls. The completed turns stay matched to their roots exactly, and the calls after the last recorded turn are shown as one provisional point at the newest call. It is marked `▷` in the TUI's timeline summary and table, and `"in_progress": true` on that checkpoint in `snapshot --json` and `watch --json` (the key is absent on every other checkpoint, and on Cursor chats). The point is taken only when at least one turn matched before it and none of the leftover calls is a compaction; a real mismatch, or a missing or incomplete `usage.json`, still falls back to one point per model call.
- The status line and the readers of `current.json` (`ctxviz open`, an unpinned `ctxviz tui`) no longer disagree when `XDG_CONFIG_HOME` is set for only one of them. Readers take the freshest valid `current.json` of every candidate state dir: the resolved one, `ctxviz/` in each candidate Cursor dir, and `<grok home>/ctxviz`. A Grok status line whose state dir is `$XDG_CONFIG_HOME/cursor/ctxviz` also writes `current.json` to the dir it would use without that variable (`~/.cursor/ctxviz` when `~/.cursor` exists, else `<grok home>/ctxviz`), since a reader without the variable cannot know the XDG dir. State files stay where they were, a Cursor session's `current.json` is still written once, and `CTXVIZ_STATE_DIR` remains an absolute override: with it set, only that dir is read or written.
- `ctxviz open` started by a `kitty.conf` background launch finds the Grok session when the shell profile exports `CTXVIZ_CURSOR_DIR` or `CURSOR_CONFIG_DIR`. Kitty does not pass those to a background launch, so `open` followed an old `current.json` in `~/.cursor/ctxviz` and failed. A Grok status line whose state dir is under a Cursor dir chosen by either variable now also writes `current.json` to the dir a process without them resolves (`~/.cursor/ctxviz` when `~/.cursor` exists, else `<grok home>/ctxviz`), as it already did for `XDG_CONFIG_HOME`. This replaces a `current.json` left there by an earlier Cursor session. `CTXVIZ_STATE_DIR` still turns the second copy off.
- `ctxviz open` checks that the agent window recorded in `current.json` is open in this Kitty before launching, and names the stale file as the cause. It used to fail with Kitty's `window_id is not a recognized location in window_id:N`.
- `ctxviz open` without `--focus` no longer makes the split the active window of the agent's tab when that tab is not the focused one. Kitty's `--keep-focus` only keeps the globally focused window, so the tab's previously active window is made active again, without switching tabs.
- `ctxviz doctor` reports when more than one candidate state dir holds a `current.json`, names the one that is used, and no longer suggests `export CTXVIZ_CURSOR_DIR=...` for a newer `current.json` of a Grok session in another candidate dir.

## [0.3.0] - 2026-12-02

Grok Build is now the primary target. The Cursor CLI (`cursor-agent`) is deprecated: its sessions are still read, but it gets no new work.

### Added

- Grok Build support. ctxviz reads `<grok home>/agent-host/sessions/<id>/session.sqlite` read-only, plus the `meta.json`, `usage.json`, and `grok-compactions` files beside it. `snapshot`, `watch`, `tui`, `open`, and `doctor` work on Grok sessions.
- The status line renders the breakdown and trend for Grok payloads. Configure it in `[ui.status_line]` of `~/.grok/config.toml`. A payload with a `schema_version` field is treated as Grok, and a Grok payload never searches the Cursor chat dirs. On a store error a Grok status line prints the payload-only row and exits 0, since Grok paints an error over a non-zero exit.
- The Grok home is `$CTXVIZ_GROK_DIR`, else `$GROK_HOME`, else `~/.grok`. A blank value counts as unset, and a relative path is an error.
- `--source cursor|grok` and `CTXVIZ_SOURCE` limit session selection to one source and set the status line's source. With `--chat`, `CTXVIZ_SOURCE` is only a preference: a path is used even when it is of the other source, and an id is looked up in the preferred source first, then in the other. The `--source` flag stays a constraint.
- `--chat` accepts a Grok session id, a Grok session dir, or a path to `session.sqlite`, in addition to Cursor agent ids and `store.db` paths.
- The Grok timeline shows one checkpoint per turn, with its turn number and end time from `usage.json`, and marks the turns listed in `grok-compactions` as compactions.
- `ctxviz doctor` has a Grok section: `CTXVIZ_GROK_DIR` and `GROK_HOME`, the Grok home, the `[ui.status_line]` in its `config.toml` (with the section to add when it is missing), the sessions dir `<grok home>/agent-host/sessions` with its session count and newest write, and the source recorded in `current.json`. When only Grok is set up, missing Cursor pieces are `INFO:` instead of `WARN:`.
- `current.json` records `source` and `grok_dir` for a Grok session. Files written for Cursor sessions are unchanged.
- `ctxviz open` forwards `CTXVIZ_GROK_DIR` to the Kitty split when the Grok home was set explicitly.
- The Context Explorer files Grok's `<dynamic_tools>` section (the MCP namespaces) under MCP & dynamic tools, as Grok's own breakdown does, instead of under the Conversation's first context message. Cursor chats keep the Python reference's attribution.
- `snapshot --json` and `watch --json` include `"source": "grok"` for a Grok session. Cursor JSON is unchanged (no `source` key), so it still matches the Python reference.

### Changed

- Default session selection is workspace-aware across both sources: without `--chat` or `--latest`, ctxviz picks the most recently written session of the current workspace (or `--cwd`), Grok or Cursor. A Grok session belongs to a workspace when its `meta.json` names that exact dir. A tie goes to Grok. When nothing matches, the error suggests `--latest` and names the nearest Grok session in a parent or subdirectory.
- `--latest` considers both sources.
- An unpinned TUI whose `current.json` session is gone falls back to the newest session of the same workspace, never one of another project.
- An unpinned TUI honors `--source` (and `CTXVIZ_SOURCE`): it follows only sessions of that source, and a `current.json` session of the other source is replaced by the newest session of the given source in the recorded workspace. An invalid `CTXVIZ_SOURCE` is now an error for `tui`, as for the other selecting commands, instead of being ignored. With `--chat` and no `--source` flag, every selecting command ignores an invalid `CTXVIZ_SOURCE`, so the Kitty split's `tui --chat <store>` still opens.
- The state dir defaults to `<grok home>/ctxviz` when the Cursor config dir does not exist and neither `CTXVIZ_CURSOR_DIR` nor `CURSOR_CONFIG_DIR` is set (`XDG_CONFIG_HOME` alone does not count). Existing Cursor setups keep `<cursor dir>/ctxviz`.
- The READMEs lead with Grok Build. Cursor CLI setup moved to a "Cursor CLI (deprecated)" section.

### Deprecated

- Cursor CLI (`cursor-agent`) support. It keeps working as in 0.2.0-rc.1, but new features target Grok Build only.

### Known limits

- The Grok store format is undocumented. It was observed with Grok Build 2.0.9 and one captured session on macOS; Linux was not captured. See `docs/grok-store-format.md` for the unverified points.
- When the `usage.json` turns cannot be matched exactly to the roots (or `usage.json` is missing or incomplete), the Grok timeline falls back to one point per model call, with compactions inferred from drops in the message count.
- When no Grok root carries token usage, the timeline is built from `usage.json` alone, and turns with more than one model call are estimates.
- Opening a Grok store read-only can create empty `session.sqlite-wal` and `session.sqlite-shm` files next to it, as for Cursor stores.
- Session selection and doctor examine at most the first 10,000 entries of the Grok sessions dir, in directory order; doctor says "first 10000 sessions examined" when that cap is hit. Past the cap, selection also checks the Grok session recorded in `current.json` directly, `snapshot`, `watch`, a pinned `tui` (`--cwd` or `--latest`), and `doctor` print a warning on stderr with the session they pick, and a "nothing found" error says that only the first 10,000 entries were examined and suggests `--chat <id>`. The status line never selects by scan and prints nothing.

## [0.2.0-rc.1] - 2026-10-28

### Added

- `CTXVIZ_CURSOR_DIR` overrides the Cursor config dir for ctxviz alone. Precedence: `$CTXVIZ_CURSOR_DIR`, then `$CURSOR_CONFIG_DIR`, then `$XDG_CONFIG_HOME/cursor`, then `~/.cursor`. A blank value counts as unset, and a relative path is an error.
- The status line searches every candidate Cursor dir for its session id, so it finds its store even when the shell environment and the agent disagree on the config dir.
- `ctxviz doctor` runs setup checks before the store report and prints `OK:`, `INFO:`, and `WARN:` lines for the version, the resolved dirs, the `statusLine` wiring in `cli-config.json`, chats, `current.json`, stale temp files, and Kitty. It exits 1 only when a `WARN:` line was printed.
- `--version` includes build info: `ctxviz 0.2.0-rc.1 (<commit>)`, with a `-dirty` suffix for a modified checkout, or `(unknown)` when built outside git.
- `current.json` records `cursor_dir` (the dir where the status line found the store) and `ctxviz_version`.
- `ctxviz open` passes the resolved Cursor and state dirs to the Kitty split, so the TUI uses the same dirs as the shell that opened it.
- `ctxviz tui` removes stale `.current.json.tmp.*` files older than one hour from the state dir when it starts.

### Changed

- `current.json` is written without fsync. Rename atomicity is enough for a cache rewritten on every tick, and the fsync was slow enough that the host killed the status line mid-write and left temp files behind.

### Fixed

- Chats and the default state dir follow the Cursor CLI config dir instead of always using `~/.cursor`. With a relocated config dir, the status line used to show only the payload row (no breakdown or trend) and created `~/.cursor/ctxviz`, and the TUI and `snapshot` could not find chats or picked a stale one with `--latest`.
- `ctxviz doctor` prints the resolved config, chats, and state dirs.

## [0.1.0] - 2026-10-21

Initial public release.

### Added

- `ctxviz statusline`: a category-colored context usage bar for the Cursor CLI status line, with model, workspace, git branch, diff counts, legend, and session duration. Options for a classic layout (`--layout classic`), a labeled bar (`--bar labeled`), and one-row mode (`--rows 1`).
- `ctxviz tui`: an interactive explorer tree, timeline chart, and detail pane that update live as checkpoints land, with a filter, a pager key, and a remembered explorer width.
- `ctxviz snapshot` and `ctxviz watch`: one-shot and streaming reports, as text or JSON (NDJSON for `watch`).
- `ctxviz doctor`: store diagnostics and a field dump of the latest root.
- Kitty integration: `ctxviz open` opens the TUI in a split next to the agent, tab colors and desktop notifications at 80% and 90% usage, a progress indicator, and `ctxviz notify-test`.
- Themes: Modus, Catppuccin, Rosé Pine, Tokyo Night, and Gruvbox presets, `ansi` and `none`, auto light/dark detection, and `--theme-file` for any Kitty color scheme.

### Security

- Chat stores are opened read-only with SQLite defensive mode, `trusted_schema` off, and `query_only` on; `blobs` and `meta` must be real tables, and oversized blobs are skipped.
- The protobuf decoder caps group nesting depth and field counts, so a crafted store cannot overflow the stack.
- Store text is sanitized at every terminal sink (status line, TUI, snapshot and watch output, doctor, pager files): control characters are replaced with U+FFFD.
- Agent and session ids must match `[A-Za-z0-9._-]{1,128}` with no leading dot before they become paths; `--chat` with a bad id is refused, and an explicit store file path is still accepted.
- `git` runs with a cleared environment, global and system config ignored (`GIT_CONFIG_GLOBAL=/dev/null`), hooks, fsmonitor, external diff, textconv, pager, and `core.attributesFile` disabled, every `filter.<driver>` clean and smudge command neutralized, and a 150 ms budget. `--no-git` or `CTXVIZ_NO_GIT=1` turns it off.
- Pager temp files are created with random names and mode 0600 under `<state dir>/pager/`, deleted by the overlay shell after the pager exits, and swept after one hour. The `$PAGER` value is passed with `--env` and never spliced into the shell script.
- State is written only under `~/.cursor/ctxviz` (or `$CTXVIZ_STATE_DIR`, which moves every state file), with directories 0700 and files 0600. Stdin payload, theme file, and state file reads are capped. Caveat: opening a WAL-mode store still makes SQLite create `store.db-wal` and `store.db-shm` next to it.
- No network access and no telemetry.

[Unreleased]: https://github.com/vykluong/ctxviz/compare/v0.3.1...HEAD
[0.3.1]: https://github.com/vykluong/ctxviz/compare/v0.3.0...v0.3.1
[0.3.0]: https://github.com/vykluong/ctxviz/compare/v0.2.0-rc.1...v0.3.0
[0.2.0-rc.1]: https://github.com/vykluong/ctxviz/compare/v0.1.0...v0.2.0-rc.1
[0.1.0]: https://github.com/vykluong/ctxviz/releases/tag/v0.1.0
