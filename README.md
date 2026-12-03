# ctxviz

Live context-window visualizer for interactive Grok Build TUI sessions. Grok Build is started as `grok`, and as `agent` where Grok Build owns that name; the deprecated Cursor CLI is `cursor-agent`.

ctxviz reads the session store that the agent writes as it works and shows you where your context window is going: how full it is, which categories (system prompt, tools, rules, skills, conversation) take the space, how usage grew turn by turn, and when compaction happened. It is one small Rust binary with two surfaces:

- **Status line**: a category-colored usage bar rendered inside the agent TUI, refreshed on every update.
- **Explorer TUI**: an interactive explorer tree, timeline chart, and detail pane that update live while the agent works. In Kitty it opens as a split next to the agent window.

ctxviz also still reads sessions of the Cursor CLI (`cursor-agent`), which is deprecated: see [Cursor CLI (deprecated)](#cursor-cli-deprecated).

![ctxviz TUI split next to a running agent session](docs/screenshots/tui-split.png)

*Left: an agent session with the ctxviz status line at the bottom. Right: `ctxviz tui`, opened with `ctxviz open`. The screenshots were taken with the Cursor CLI; the layout is the same for Grok Build.*

## Requirements

| Need | Why | Check |
| --- | --- | --- |
| Rust toolchain (built with 1.89) | builds the binary | `cargo --version` |
| Grok Build TUI (`grok`) | the sessions ctxviz visualizes | `grok --version` |
| macOS or Linux | reads the Grok home (`~/.grok` by default) | |
| Kitty 0.49 or newer, optional | `ctxviz open`, tab colors, notifications | `kitty --version` |
| `python3` and `jq`, optional | only for the golden check against the Python reference (Cursor stores) | |

The session store format was observed with Grok Build 2.0.9 on macOS. No Rust toolchain yet? Install it with [rustup](https://rustup.rs):

```sh
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
```

If you prefer not to pipe a script into your shell, the rustup [other installation methods](https://rust-lang.github.io/rustup/installation/other.html) page has standalone installers with checksums. A package manager works too, for example `brew install rustup` on macOS or your distribution's `rustup` package on Linux.

## Install

```sh
git clone https://github.com/vykluong/ctxviz.git   # or git@github.com:vykluong/ctxviz.git over SSH
cd ctxviz
cargo install --path ctxviz --locked
ctxviz --version        # ctxviz 0.3.1 (<commit>)
```

This puts `ctxviz` in `~/.cargo/bin`. Make sure that directory is on your `PATH` (rustup adds it for you).

## Quick start

### 1. Put the usage bar in the Grok status line

Add a `[ui.status_line]` section to `~/.grok/config.toml` (or `config.toml` in your [Grok home](#where-ctxviz-looks)), with the absolute path to the binary (`command -v ctxviz` prints it):

```toml
[ui.status_line]
type = "command"
command = "/absolute/path/to/ctxviz statusline"
padding = 2
```

Grok reads this section only at startup, so restart `grok` after editing the file. Run `ctxviz doctor` to confirm: the Grok section should print `OK: [ui.status_line] in <grok home>/config.toml runs this binary`, and any `WARN:` line says what is still wrong. Then start a session and send one message:

```sh
cd ~/code/app
grok
```

![ctxviz status line rows](docs/screenshots/statusline-rows.png)

The status line has two rows. At 118 columns it looks like this:

```
Claude Opus 5.5  ‹300K Medium›  ████████░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░  ~36.4K/300K  11m
~/code/app  git:main  +41 −7                       ■ chat 22.3K  ■ tools 7K  ■ sys 3.3K
```

And at 64 columns:

```
Claude Opus 5.5  ‹300K Medium›  █░░░░░░░░░░░  ~36.4K/300K  11m
~/code/app  git:main  +41 −7     ■ chat 22.3K
```

What the rows mean:

1. **Usage.** The **model name** in bold, the parameter badge in `‹›` (for example `‹300K Medium›`), a **stacked bar** with one color per category, `~used/max` tokens, and the **session duration** since the session store was created (`11m`, `1h 04m`). The bar takes every column the text does not need, so it grows with the terminal; both rows stop two cells short of the right edge. When fewer than 10 bar cells are left, the row drops the badge, then shortens the model to its family (`Opus 5.5`), then drops the duration.
2. **Place.** The shortened **workspace path** with the leaf in bold, `git:` plus the branch, and the working tree's line counts against `HEAD` as `+added −deleted` (omitted when clean). Right-aligned to the same edge: a **legend** with the three largest categories, largest first, each as a swatch, a short name (`sys`, `tools`, `rules`, `skills`, `mcp`, `agents`, `summary`, `chat`) and its token count. When the legend does not fit it shows two entries, then one, then none; the path shortens to its leaf before the branch is touched. Rows are cut, never wrapped.

Category colors follow the Cursor desktop Context Usage panel (gray system prompt, purple tools, ochre skills, magenta MCP, blue subagents, red-orange conversation) and only identify a category. Usage bands appear on the Kitty tab color and, in the other layouts, on the percent text.

The branch is read from `.git/HEAD`. The diff counts come from `git diff --shortstat HEAD`, run after a quick `git config` lookup of the repository's filter drivers; both calls share a 150 ms budget, after which git is killed and the counts are skipped, so a large working tree cannot stall the status line. Add `--no-git` to the command (or set `CTXVIZ_NO_GIT`, see [Environment variables](#environment-variables)) to never run `git` or read `.git` in the workspace; the branch and diff counts are omitted. The command runs in about 10 ms on a typical store plus the git call. Until the session has a root with token details (before the first turn finishes), the row is built from the payload alone: the bar is single-colored, scaled from the payload's numbers, and the legend and duration are absent. If the store cannot be read, a Grok status line logs the reason to stderr and still prints that payload-only row, because Grok paints an error over a status line command that exits non-zero.

`--layout classic` restores the previous two-row layout: the bar, the percent with its band glyph, `used/max` and the legend on row 1 (folding into `■ +n more` and swatches as the row narrows), then the model, badge, path, `git:branch` and a `trend` sparkline with `Δ` on row 2:

```
████░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░ 11% ● ~33K/300K  ■ system 3.3K ■ tools 7K ■ chat 18.9K ■ +3 more 3.9K
Claude Opus 5.5  ‹Medium›  ~/code/app  git:main                             trend ▁▁▂▂▃▅▅▆▆▇▇█ Δ +198
```

The default wide layout has no trend, for Grok and Cursor alike. To see the sparkline of recent checkpoints and the last `Δ`, use `--layout classic` or `--rows 1` in the command, for example `command = "/absolute/path/to/ctxviz statusline --layout classic"` in `[ui.status_line]`, and restart `grok`.

The glyph after the classic percent shows the usage band, and the percent text takes the same color:

| Glyph | Band | Remaining context |
| --- | --- | --- |
| `●` | good | more than 70% |
| `◐` | warn | more than 40% |
| `◑` | low | more than 20% |
| `○` | critical | 20% or less |

`--bar labeled` paints each category segment as a solid background block and writes its short name (for example `tools` or `chat`) inside the segment when it is wide enough, so the bar labels itself. It relies on background colors, so check that it renders in your terminal before relying on it. The `none` theme falls back to the plain bar.

For a single row, add `--rows 1` to the command (`ctxviz statusline --rows 1`). It keeps the bar, the percent, `used/max`, the model, the `‹effort›` badge, the trend with its `Δ`, and the classic legend, but never shows the path or the git branch. When the row is too narrow it folds the legend, shows swatches only, drops the legend, then drops the `Δ`, the trend, the badge, and `used/max`, and finally shrinks the bar.

The status line decides which agent sent the payload from `--source cursor|grok`, else the `CTXVIZ_SOURCE` variable (an invalid value is logged and ignored), else Grok when the payload has a `schema_version` field, else Cursor. A Grok payload is looked up only in the Grok home, never in the Cursor chat dirs.

#### Themes

`statusline`, `tui`, `notify-test`, and `open` (which forwards them to the TUI) accept the same theme flags. `--theme <value>` beats the `CTXVIZ_THEME` environment variable, which beats auto detection. `snapshot` and `watch` take the same flags but color only on a terminal unless `--theme` or `--theme-file` is passed explicitly. Values:

- `auto`: detect (the default).
- `light`, `dark`: Modus Operandi or Modus Vivendi.
- A family name (`modus`, `catppuccin`, `rose-pine`, `tokyo-night`, `gruvbox`): picks the light or dark preset by detection.
- `<family>-light`, `<family>-dark`: a specific preset, for example `catppuccin-dark`.
- `ansi`: the terminal's 16 colors.
- `none`: no color.

| Family | Light preset | Dark preset |
| --- | --- | --- |
| `modus` (default) | Modus Operandi | Modus Vivendi |
| `catppuccin` | Latte | Mocha |
| `rose-pine` | Dawn | Rosé Pine |
| `tokyo-night` | Day | Night |
| `gruvbox` | Light | Dark |

Auto detection checks, in order:

1. `NO_COLOR` (non-empty) or `TERM=dumb`: no color. These win even over `--theme`.
2. `COLORTERM` other than `truecolor` or `24bit`: `ansi`.
3. `TERM_THEME=light` or `TERM_THEME=dark` (Kitty exports it).
4. The background field of `COLORFGBG`.
5. Otherwise light.

When `TERM_THEME` is unset, the TUI additionally asks the terminal for its background color (OSC 11) before falling back to `COLORFGBG`.

To match any Kitty color scheme, pass `--theme-file <path/to/kitty.conf>` instead of `--theme`. ctxviz reads `foreground`, `background`, and `colorN`. If the file's background and foreground match a built-in preset it uses that preset; otherwise it derives the chrome colors from the file.

The status line never queries the terminal. When detection picks wrong, set `CTXVIZ_THEME` or pass the flag in the status line command:

```toml
command = "/absolute/path/to/ctxviz statusline --theme dark"
```

### 2. Look at a session right now

Run this from a directory where you have used `grok` before:

```sh
ctxviz snapshot
```

![ctxviz snapshot output](docs/screenshots/snapshot.png)

The header is the breakdown recorded in the session's latest root. The Context Explorer below it is rebuilt locally from the message blobs, so child rows are `chars / 4` estimates and are marked with `~`.

Useful variations:

```sh
ctxviz snapshot --depth 3          # expand the explorer tree further (0 hides it)
ctxviz snapshot --latest           # most recently written session in any workspace
ctxviz snapshot --cwd ~/code/app   # newest session for another workspace
ctxviz snapshot --json | jq .percent
ctxviz snapshot --json | jq '.breakdown[] | [.label, .estimatedTokens]'
```

The JSON from `snapshot --json` and `watch --json` has `"source": "grok"` for a Grok session. A Cursor chat has no `source` key, so its JSON still matches the Python reference.

`snapshot` and `watch` take the same `--theme` and `--theme-file` flags as the status line (see [Themes](#themes)). They color only on a terminal unless you pass a theme explicitly, so piped output stays plain.

If you see `no Grok session for workspace <dir>`, no session recorded that exact directory as its workspace. The error says when sessions exist in a parent or subdirectory. Pass `--latest` or `--cwd`, or start `grok` there first. See [Choosing which session to read](#choosing-which-session-to-read).

### 3. Open the interactive explorer

```sh
ctxviz tui                 # follow the session the status line last saw
ctxviz tui --latest        # or pin the most recent session anywhere
```

The TUI watches the store and redraws when a new root lands, so run it in a second terminal while the agent works. Two flags change the layout:

```sh
ctxviz tui --split 50          # explorer takes 50% of the width
ctxviz tui --timeline-rows 12  # timeline is 12 rows tall
```

By default the explorer is 36 columns or 35% of the width, whichever is wider, and the timeline is 35% of the body height (between 10 and 16 rows). At 118 columns it looks like this:

```
████░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░ 11% ● ~33K/300K  ■ system 3.3K ■ tools 7K ■ chat 18.9K ■ +3 more 3.9K
Example chat · claude-opus-5-5 · 17 ckpts · 0 compactions
╭ Explorer ─────────────────────────────╮╭ Timeline · 17 ckpts · 0 compactions ──────────────────────────────────────╮
│▾ ■ Conversation                ~18,873││#17 33.0K/300.0K 11% Δ +198 · Convers│ #    msgs   used     Δ        ▼     │
│  ▸ Before first user message      ~660││34.6K│                ⢀⣀⠤⠤⠤⠤⠤⠤⠤⠤⠤⠤⠤⠤⢲│ 11   19     32.0K    +1.1K          │
│  ▾ Turn 1                       ~9,630││     │        ⡠⠊⠉⠉⠉⠉⠉⠉⠁             ⢸│ 12   20     32.0K    0              │
│      User Message                  ~58││24.1K│ ⢀⠖⠒⠒⠒⠊⠉                      ⢸│ 13   21     32.2K    +159           │
│      Tool: Read                    ~20││     │⢀⠎                            ⢸│ 14   22     32.2K    0              │
│      Tool Result: Read            ~936││13.6K│⠎                             ⢸│ 15   24     32.5K    +329           │
│  ▸ Turn 2                         ~861││     └───────────────────────────────│ 16   26     32.8K    +286           │
│  ▸ Turn 3                         ~289││     1                             17│ 17   27     33.0K    +198        ◀  │
│  ■ Tool definitions (server-si… ~6,983│╰─────────────────────────────────────┴─────────────────────────────────────╯
│▸ ■ System prompt                ~3,271│╭ Detail · User Message · message · Conversation · 231 chars · ~58 tokens ──╮
│▸ ■ Skills                       ~1,775││<user_query>                                                               │
╰───────────────────────────────────────╯╰───────────────────────────────────────────────────────────────────────────╯
 q quit · tab panel · j/k move · enter/l expand · h collapse · / filter · g/G · [ ] width · o pager · n notify 80%
```

What each part shows:

- **Header** (top, no border): row 1 is the status line's first row, built by the same code, so the bar, percent, and legend always agree with the agent's status line. Row 2 is the session name, the model, and the number of checkpoints and compactions.
- **Explorer** (left): the context tree. Top-level rows carry a `■` swatch in their category color, the same color the header bar and legend use. Expand a conversation turn to see every message, tool call, and tool result with its token estimate.
- **Timeline** (top right): a summary of the selected checkpoint, a chart of used tokens per checkpoint, and a table with one row per checkpoint (`#`, `msgs`, `used`, `Δ`, `▼`). For a Grok session a checkpoint is a turn or a model call (see [What differs for Grok](#what-differs-for-grok)). Compactions are marked `▼` in the summary, the table, and on the chart's x axis. The provisional point of a Grok turn that is still running is marked `▷` in the summary (`▷ running`) and in the table's `▼` column. The selected checkpoint has `◀` in the table and a vertical line in the chart. When the panel is narrower than 60 columns inside, the table moves below the chart. With fewer than 8 rows inside, it shows only the summary and a sparkline.
- **Detail** (bottom right): the selected node's text. The panel title carries its label, kind, category, character count, and token estimate.

Keys:

| Key | Action |
| --- | --- |
| `j` / `k`, arrows | move (explorer or timeline, depending on focus) |
| `enter` / `l` | expand the node, or step into it when already open |
| `h` | collapse, or jump to the parent |
| `g` / `G` | first / last row |
| `/` | filter the explorer by label (`esc` clears) |
| `tab` / `shift+tab` | cycle focus: explorer, timeline, detail |
| `[` / `]` | narrow or widen the explorer by 4 columns (from any panel, not while typing a filter) |
| `J` / `K` | scroll the detail pane by one line (from the explorer or the detail pane) |
| `PgUp` / `PgDn` | move the explorer selection by 10 rows, or scroll the detail pane by 10 lines when it has focus |
| `o` | open the selected node's text in `$PAGER` (Kitty overlay) |
| `n` | cycle the notification threshold: 80%, 90%, 95%, off |
| `q`, `ctrl+c` | quit |

The explorer stays between 24 columns and 80% of the width. The width you set with `[` and `]` is remembered in `tui.json` in the [state dir](#files-ctxviz-writes) for the next run, and `--split` overrides it.

Without `--chat`, `--cwd`, or `--latest` the TUI follows the session in `current.json`, which the status line writes, and switches when the status line moves to another session. It reads the freshest `current.json` of every candidate state dir (see [Where ctxviz looks](#where-ctxviz-looks)), so it follows the status line even when the two run with different environments. When that session is gone it picks the newest session of the same workspace, never one of another project. Before the status line has run at all, it shows the most recently written session anywhere. With `--source` (or `CTXVIZ_SOURCE`) it follows only sessions of that source: when `current.json` records a session of the other source, it shows the newest session of the given source in the recorded workspace, and it does not switch to sessions of the other source. An invalid `CTXVIZ_SOURCE` is an error (with `--chat` it is ignored). Any of the three flags pins the session instead.

### 4. Kitty: one key to open the explorer next to the agent

Kitty integration needs remote control. Add these two lines to `~/.config/kitty/kitty.conf` and restart Kitty:

```conf
allow_remote_control socket-only
listen_on unix:${XDG_RUNTIME_DIR}/kitty
```

ctxviz only talks to Kitty over the socket, so `socket-only` is enough; `yes` would also let escape sequences in any program's output drive Kitty. Put the socket in a directory only you can read. `XDG_RUNTIME_DIR` is private (mode 0700) on most Linux systems, but on macOS it is usually unset; there, create a private directory first (`mkdir -m 700 ~/.local/run`) and use `listen_on unix:/Users/<you>/.local/run/kitty`. A path such as `unix:/tmp/kitty-$USER` is still visible to every user on the machine.

Check it works with `kitten @ ls`, which should print JSON. Then, from the Kitty tab where the agent is running (or from any shell in that Kitty instance):

```sh
ctxviz open            # opens the TUI in a split next to the agent, keeps the agent focused
ctxviz open --focus    # same, but focus the split if it is already open
```

`ctxviz open` finds the agent window and the session store from `current.json` in the [state dir](#files-ctxviz-writes), which the status line writes on every update. So the status line must be configured first, and the agent must have rendered at least once. Like the TUI, it takes the freshest `current.json` of the candidate state dirs, and a Grok status line also writes `current.json` where a process without your shell's variables looks, so a shortcut that Kitty starts without your shell's `XDG_CONFIG_HOME`, `CTXVIZ_CURSOR_DIR`, or `CURSOR_CONFIG_DIR` still finds the session. It passes its resolved state dir (and Cursor dir) to the split as `CTXVIZ_STATE_DIR` and `CTXVIZ_CURSOR_DIR`, and `CTXVIZ_GROK_DIR` when the Grok home was set explicitly with `CTXVIZ_GROK_DIR` or `GROK_HOME` (all with `kitten @ launch --env`), so the TUI reads the same dirs as the `ctxviz open` that started it.

For a keyboard shortcut, add to `kitty.conf`, replacing the path with the output of `command -v ctxviz`:

```conf
map cmd+shift+c launch --type=background --allow-remote-control /Users/you/.cargo/bin/ctxviz open
```

Both parts matter. A background launch does not inherit your shell's `PATH` (Kitty started from the Dock or Finder sees only the system `PATH`), so a bare `ctxviz` is not found. It also gets no `KITTY_LISTEN_ON` unless `--allow-remote-control` is given, which hands it a private remote control socket. For the same reason it does not see variables exported in your shell profile; if you set `GROK_HOME` or `CTXVIZ_GROK_DIR`, add it to the mapping with `--env`, for example `--env CTXVIZ_GROK_DIR=/Users/you/.grok-work`.

Notes:

- The split is placed with `--location=vsplit`. For a true side-by-side split the tab must use Kitty's `splits` layout; other layouts (`fat`, `tall`, `stack`) place the new window wherever that layout decides. Switch a tab with `kitten @ goto-layout splits`, or put `splits` first in `enabled_layouts`.
- Running `ctxviz open` twice does not open a second split. It reports the existing window id.
- Without `--focus`, a split opened while the agent's tab is in the background does not take over that tab: the window that was active there stays active.
- If the agent window recorded in `current.json` is no longer open (a stale file, or one from another Kitty instance), `ctxviz open` says so instead of launching. Send a message in the agent so the status line rewrites the file.

While the status line runs inside Kitty it also colors the agent's tab when usage crosses 80% (orange) and 90% (red), with hysteresis so the color does not flap. The TUI sends a desktop notification on the same crossings (threshold set with `n`) and shows a progress indicator in the tab while a checkpoint is less than two seconds old. Try all three without waiting for a real 85% session:

```sh
ctxviz notify-test --percent 85    # tab turns orange, notification fires
ctxviz notify-test --percent 95    # tab turns red
ctxviz notify-test --percent 10    # back to the theme color
```

## Other commands

### Stream snapshots as they happen

```sh
ctxviz watch                         # re-renders the snapshot on every checkpoint
ctxviz watch --json | jq -c '{percent, used: .usedTokens}'
ctxviz watch --json --interval 1 >> usage.ndjson
```

Text mode clears the screen and redraws. JSON mode emits one line per checkpoint (NDJSON) and includes the `timeline`, so it is handy for logging a long session.

### Diagnose setup and a store

```sh
ctxviz doctor
ctxviz doctor --latest   # takes the same session selectors as snapshot
```

Doctor first checks the setup. Each line starts with a level:

| Level | Meaning |
| --- | --- |
| `OK:` | the check passed |
| `INFO:` | worth knowing, but not a fault (for example, no session yet, or the shell is not in Kitty) |
| `WARN:` | misconfiguration; the line says what is wrong and, where it can, how to fix it |

It prints the version, the Cursor CLI checks (see [Doctor's Cursor checks](#doctors-cursor-checks)), then a Grok section:

- **Variables.** `CTXVIZ_GROK_DIR` and `GROK_HOME` as doctor sees them (`-` when unset).
- **Grok home.** The resolved dir and the variable that chose it, as `grok home: <path> (from $GROK_HOME)`, or an `INFO:` when it does not exist yet.
- **Status line wiring.** `<grok home>/config.toml` (capped at 1 MiB): when it is missing or has no `[ui.status_line]`, doctor prints the section to add. `OK:` when the command runs this binary with `statusline`. An `INFO:` when `type` is `"disabled"` (also when it is missing), `"off"`, `"none"`, `"hidden"`, or `"builtin"`, since Grok then runs no command; when doctor cannot resolve the program without a shell (for example a program word with a variable, escape, or other shell syntax in it, or a `~user` path); when the command runs something other than a ctxviz binary, such as a wrapper script; or when this binary's own path is unknown. A `WARN:` when the file is not a regular file, unreadable, or not valid TOML, the section is not a table, `type` is not a string or is any other value, the command is empty, its program is not found, it runs another ctxviz binary, or it runs this binary without `statusline`. When the section exists, doctor adds the reminder that Grok reads it only at startup.
- **Sessions.** The Grok `sessions` dir with its project and session counts and the age of the newest write.
- **`current.json` source.** Whether the status line last ran for Grok or Cursor, from the `current.json` that `open` and the TUI use (see [Doctor's Cursor checks](#doctors-cursor-checks)). A `WARN:` when it recorded a different Grok home than the one your shell resolves, with the `export CTXVIZ_GROK_DIR=...` that fixes it.

When only Grok is set up (its status line runs this binary and the Cursor dir is the `~/.cursor` default), a missing Cursor setup is reported as `INFO:`, not `WARN:`.

Then, when a session is found, it prints the store report: the resolved store path and what the store holds, down to a field-by-field dump of the latest root protobuf. Without a store it prints `INFO: no store` and the reason. Run it first if `snapshot` prints nothing useful after an agent update.

Doctor exits 1 only when it printed a `WARN:` line, and 0 otherwise, including when there is no store or no Kitty. It is read-only: it writes no state and removes nothing.

## Choosing which session to read

`snapshot`, `watch`, `tui`, and `doctor` share the same selectors:

| Flag | Picks |
| --- | --- |
| none | the most recently written session for the current directory, Grok or Cursor |
| `--cwd <dir>` | the most recently written session for that workspace |
| `--latest` | the most recently written session in any workspace (overrides `--cwd`) |
| `--chat <id>` | that session, looked up as a Grok session id first, then as a Cursor agent id (see below for `--source`) |
| `--chat <path>` | a `session.sqlite` or `store.db` file, or a session dir that holds one |
| `--source cursor\|grok` | only sessions of that source (default: both); `CTXVIZ_SOURCE` sets the same |

The selection rule:

- A Grok session belongs to a workspace when one of the `workspacePaths` in its `meta.json` names exactly that dir (compared as recorded and canonicalized); a parent or child does not count. A Cursor chat belongs to it when it lives under the workspace's project hash.
- Sessions rank by their last write: for Grok the later of `updatedAtMs` and the store's file times, for Cursor the file times. A tie goes to Grok.
- When nothing matches, the error suggests `--latest` and, when Grok sessions exist in a parent or subdirectory of the workspace, counts them and names the nearest.
- At most the first 10,000 entries of the Grok sessions dir are examined. Past that, the Grok session recorded in `current.json` is also checked directly, `snapshot`, `watch`, and a pinned `tui` (`--cwd` or `--latest`) print a warning on stderr with the session they pick (an unpinned `tui` follows the status line's session and prints no such warning), and a "nothing found" error says the scan stopped and suggests `--chat <id>`.
- With `--chat`, `--source` is a constraint and `CTXVIZ_SOURCE` only a preference. A `--chat` path whose source conflicts with `--source` is an error; one that conflicts with `CTXVIZ_SOURCE` is used anyway, so an inherited variable never blocks an explicit file. A `--chat` id is looked up only in the `--source` source; with only `CTXVIZ_SOURCE`, in that source first and then the other. With `--chat` and no `--source`, an invalid `CTXVIZ_SOURCE` is ignored; without `--chat` it is an error, and an invalid `--source` is always one.

A session id must match `[A-Za-z0-9._-]{1,128}` and must not start with a dot; anything else is rejected unless it names an existing file or session dir, which is opened directly. The same rule applies to the status line payload's `session_id`.

## Where ctxviz looks

Grok sessions are read from `<grok home>/agent-host/sessions/<session id>/session.sqlite`, plus the `meta.json`, `usage.json`, and `grok-compactions` files beside it. The Grok home is:

1. `$CTXVIZ_GROK_DIR`, when set and not blank: ctxviz's own override, for when the agent runs with a different home than your shell;
2. else `$GROK_HOME`, when set and not blank;
3. else `~/.grok`.

A value that is only whitespace counts as unset. A relative path is an error naming the variable. `ctxviz doctor` prints the home it resolved and which variable chose it. [`docs/grok-store-format.md`](docs/grok-store-format.md) describes the store in detail.

The state dir (see [Files ctxviz writes](#files-ctxviz-writes)) is:

1. `$CTXVIZ_STATE_DIR`, when set and non-empty;
2. else `ctxviz/` in the Cursor config dir, when that dir exists or was chosen by `CTXVIZ_CURSOR_DIR` or `CURSOR_CONFIG_DIR` (see [Where ctxviz looks for Cursor chats](#where-ctxviz-looks-for-cursor-chats));
3. else `<grok home>/ctxviz`, when the Grok home exists;
4. else `~/.cursor/ctxviz`.

Step 2 counts a Cursor dir chosen by `CTXVIZ_CURSOR_DIR` or `CURSOR_CONFIG_DIR` even when that dir does not exist, so with `CURSOR_CONFIG_DIR` set, state goes to `$CURSOR_CONFIG_DIR/ctxviz`, which ctxviz creates even when no Cursor CLI is installed. `XDG_CONFIG_HOME` (common on Linux) is not a Cursor setting: `$XDG_CONFIG_HOME/cursor/ctxviz` is used only when `$XDG_CONFIG_HOME/cursor` exists. So on a machine without a Cursor dir and without those two variables, state goes to `<grok home>/ctxviz`; on a machine whose Cursor config dir exists (`~/.cursor`, or `$XDG_CONFIG_HOME/cursor` when that variable is set), it stays in `<cursor dir>/ctxviz`. Set `CTXVIZ_STATE_DIR` to put it elsewhere; `ctxviz doctor` prints the state dir it uses.

Because step 2 depends on `XDG_CONFIG_HOME`, the status line (which runs in the agent's environment), your shell, and a `ctxviz open` started by Kitty can resolve different state dirs when only some of them have that variable. ctxviz handles this for `current.json`, the one file they share:

- **Readers look in every candidate state dir.** `ctxviz open`, an unpinned `ctxviz tui`, and the other commands that read `current.json` check the resolved state dir, then `ctxviz/` in every candidate Cursor dir (`$CTXVIZ_CURSOR_DIR`, `$CURSOR_CONFIG_DIR`, `$XDG_CONFIG_HOME/cursor`, `~/.cursor`), then `<grok home>/ctxviz`. They use the valid file with the newest `ts`; a tie goes to the resolved state dir, and a `ts` more than 5 seconds in the future ranks last. Every file gets the same checks as before (1 MiB cap, valid session id).
- **A Grok status line under `$XDG_CONFIG_HOME/cursor` writes a second copy.** A reader without `XDG_CONFIG_HOME` cannot know that dir. So when the status line's state dir is `$XDG_CONFIG_HOME/cursor/ctxviz`, a Grok session's `current.json` is also written to the state dir the same environment would use without the variable: `~/.cursor/ctxviz` when `~/.cursor` exists, else `<grok home>/ctxviz`. Only `current.json` is copied, with the same modes; a Cursor session is written once, as before.
- **`CTXVIZ_STATE_DIR` turns both off.** With it set, that dir is the only one read or written.

Everything else (`tui.json`, `open.log`, the timeline caches, pager files) stays in the resolved state dir of the process that writes it. `ctxviz doctor` says which `current.json` is used when more than one candidate dir holds one.

## What differs for Grok

- **Timeline.** Grok writes a new root for every model call, with no turn id. ctxviz groups the roots into one checkpoint per turn, with the turn number and end time from `usage.json`, only when the turns match the roots exactly (each turn's input plus output tokens equal the sum of its calls' sizes). `usage.json` gets a turn's entry when the turn ends, so the model calls of a turn that is still running come after the last matched turn: they are shown as one provisional point at the newest call, marked `▷` in the TUI and `"in_progress": true` in the JSON, with no turn number or end time. When the turn ends, that point becomes the turn's checkpoint. When the turns cannot be matched exactly, or `usage.json` is missing or incomplete, the timeline falls back to one point per model call. When no root carries token usage at all, the points come from `usage.json` alone and are estimates for turns with more than one call.
- **Compactions.** A turn whose id is in `grok-compactions` is marked as a compaction. In the per-call fallback, a drop in the message count marks one.
- **Compaction summary.** In the Context Explorer, the summary that `/compact` leaves in place of the history is filed under Summarized conversation as "Compaction summary", where Grok's own breakdown counts it, instead of under Conversation. Grok marks the summary only by its text, so ctxviz moves a message only when the session is a Grok session, Grok's breakdown reports summary tokens, and the message is a `user` message before the first user query whose content is a plain string starting with exactly `[Previous conversation summary]: `. Anything else stays under Conversation. See [`docs/grok-store-format.md`](docs/grok-store-format.md#compaction-summary-message) for what is unverified.
- **Status line errors.** A store that cannot be read yields the payload-only row and exit 0, not an empty row and exit 1 as for Cursor.
- **Unverified format.** The store format is undocumented and was observed with one Grok Build version (2.0.9) on macOS. See the gaps listed in [`docs/grok-store-format.md`](docs/grok-store-format.md#known-gaps-and-unverified-points).

## Files ctxviz writes

Every file ctxviz writes lives in its [state dir](#where-ctxviz-looks), except the second copy of `current.json` noted below:

| Path in the state dir | Purpose |
| --- | --- |
| `current.json` | session the status line last saw: session id, store path, cwd, Kitty window id, model, the version of the ctxviz that wrote it (`ctxviz_version`), and either the source and Grok home (`source`, `grok_dir`) for a Grok session or the cursor dir the store was found in (`cursor_dir`) for a Cursor one. Rewritten on every status line update with an atomic rename, without fsync. A Grok session can get a second copy in another candidate state dir (see [Where ctxviz looks](#where-ctxviz-looks)) |
| `tui.json` | TUI layout remembered across runs: explorer width set with `[` and `]` |
| `open.log` | one line per failed `ctxviz open` (background launches have no window for stderr), rotated to `open.log.1` past 256 KiB |
| `<session id>.json` | timeline cache: checkpoints, last scanned rowid, last notified band (an id that fails the [id rules](#choosing-which-session-to-read) gets a hashed `invalid-<md5>.json` name instead). A cache larger than 1 MiB is not read back: for a Grok session the status line rebuilds a smaller one in its place, and for a Cursor chat it rescans on every update |
| `pager/` | short-lived temp files for the TUI's `o` key, mode 0600, deleted after the pager exits |
| `.<name>.tmp.*` | temp files of an atomic write interrupted before its rename; ones older than one hour are removed when `ctxviz tui` starts |

New directories are created with mode 0700 and files with mode 0600. Deleting any of these files is safe; the next run rebuilds what it needs from the store.

Outside the state dir, the only files that appear because of ctxviz are SQLite's `-wal` and `-shm` sidecars next to a session store (see [Privacy and security](#privacy-and-security)).

### Environment variables

- **`CTXVIZ_GROK_DIR`**: the Grok home ctxviz uses, ahead of `GROK_HOME`. Set it when the agent runs with a different home than your shell.
- **`GROK_HOME`**: where Grok keeps its config and sessions (see [Where ctxviz looks](#where-ctxviz-looks)).
- **`CTXVIZ_SOURCE`**: `cursor` or `grok`. Limits session selection to that source and forces the status line's source, like `--source`.
- **`CTXVIZ_STATE_DIR`**: when set and non-empty, moves the whole state dir, so every file above goes there instead. It is then the only dir `current.json` is read from or written to.
- **`CTXVIZ_NO_GIT`**: any value other than empty, `0`, or `false` (any case) acts like `--no-git` on the status line.
- **`CTXVIZ_THEME`**: the default theme (see [Themes](#themes)).
- **`CTXVIZ_CURSOR_DIR`**, **`CURSOR_CONFIG_DIR`**, **`XDG_CONFIG_HOME`**: the Cursor CLI config dir (see [Cursor CLI (deprecated)](#cursor-cli-deprecated)). They move the Cursor chats ctxviz reads and the default state dir (`XDG_CONFIG_HOME` only when `$XDG_CONFIG_HOME/cursor` exists).

## Privacy and security

ctxviz runs entirely on your machine. It makes no network connections and has no telemetry, so nothing from your sessions leaves the machine.

- **Reads.** Grok session stores under `<grok home>/agent-host/sessions` and Cursor chat stores under `<cursor dir>/chats`, opened read-only with SQLite's defensive mode, `trusted_schema` off, and `query_only` on. The Grok `meta.json`, `usage.json`, and `grok-compactions` files are read with size caps; a FIFO or other non-regular file is treated as missing, and so is a symlink on platforms where ctxviz knows the `O_NOFOLLOW` flag. It also reads the status line payload on stdin, its own state files, `.git/HEAD` in the workspace, and a `--theme-file` when you pass one. `ctxviz doctor` also reads `<grok home>/config.toml` and `cli-config.json` in the candidate cursor dirs (each capped at 1 MiB) and inspects only the status line settings.
- **Writes.** The files listed in [Files ctxviz writes](#files-ctxviz-writes), under the state dir. ctxviz never modifies a session store.
- **SQLite sidecars.** Opening a WAL-mode store, even read-only, makes SQLite create `-wal` and `-shm` files next to it (`session.sqlite-wal`, `store.db-wal`, and so on) when they are missing, and they stay after ctxviz exits. This is the only write ctxviz causes outside its state dir. The agent leaves the same two files while a session is live. When SQLite cannot create those files (a Grok session dir ctxviz cannot write to) and no `-wal` exists beside the database, ctxviz opens the store in SQLite's immutable mode instead.
- **Pager files.** Pressing `o` in the TUI writes the selected node's sanitized text to a randomly named file with mode 0600 under `<state dir>/pager/`. The shell in the Kitty overlay deletes it after the pager exits. Files older than one hour, left behind when the overlay never finished, are swept when the TUI starts.
- **Runs `git`.** It runs in the workspace for the diff counts with a cleared environment (only `PATH` and `HOME` kept), `GIT_CONFIG_GLOBAL=/dev/null`, and `GIT_CONFIG_NOSYSTEM=1`, so your global and system git config, including aliases, are ignored. Command-line overrides disable hooks, fsmonitor, the external diff, the git pager, and `core.attributesFile`. Textconv is off, and every `filter.<driver>` clean, smudge, and process command is replaced with a no-op. Both git calls share a 150 ms budget. Turn git off with `--no-git` or `CTXVIZ_NO_GIT=1`.
- **Runs Kitty and your pager.** Inside Kitty it runs `kitten @` over the `KITTY_LISTEN_ON` socket. When you press `o`, the overlay runs `$PAGER` as the TUI sees it (default `less`). The value is passed to the overlay with `kitten @ launch --env` and is never spliced into the shell script, so shell syntax in it is not evaluated; it is only split into words, so `less -R` still works.
- **Terminal output.** Session text is sanitized before it is printed: control characters become U+FFFD, so a session cannot send escape sequences to your terminal.

See [SECURITY.md](SECURITY.md) for the threat model, accepted risks, and how to report a vulnerability.

## Troubleshooting

- **Status line is blank or stale.** Grok reads `[ui.status_line]` only at startup: restart `grok` after editing `config.toml`. Then run the command by hand with a sample payload and look at stderr:

  ```sh
  echo '{"schema_version":1,"session_id":"<id>","cwd":"'"$PWD"'","model":{"display_name":"Grok"},"context_window":{"context_tokens":30000,"context_window_size":200000},"render_width_chars":120}' | ctxviz statusline
  ```

  Any `ctxviz statusline: ...` message on stderr is the reason the breakdown is missing. This payload carries `schema_version`, so it exercises the Grok path; to test a Cursor status line, see [Cursor troubleshooting](#cursor-troubleshooting).
- **`ctxviz open: not in Kitty`.** `KITTY_LISTEN_ON` is not set in that shell. Check the `listen_on` line in `kitty.conf` and restart Kitty.
- **The `kitty.conf` shortcut does nothing.** A background launch has no window, so its errors are invisible. Every failed `ctxviz open` appends a line to `open.log` in the state dir (`ctxviz doctor` prints the state dir). A `not in Kitty` line means the mapping lacks `--allow-remote-control`. If Kitty shows a "Failed to run background process" window instead, use the absolute path to `ctxviz` (see section 4).
- **The TUI or `ctxviz open` cannot find the session.** Run `ctxviz doctor` from the same shell. Its `WARN:` lines name the cause, for example a shell that resolves a different Grok home than the agent (set `CTXVIZ_GROK_DIR`), no `[ui.status_line]` in `config.toml`, or a status line command that points at another binary. See [Diagnose setup and a store](#diagnose-setup-and-a-store).
- **Not sure which build is installed.** `ctxviz --version` shows the commit it was built from: `ctxviz 0.3.1 (<commit>)`, `(<commit>-dirty)` when the checkout had uncommitted changes, or `(unknown)` when built without git. Compare it with `git rev-parse --short=10 HEAD` in your checkout to tell whether the installed binary is the one you built; reinstall with `cargo install --path ctxviz --locked --force`.
- **The timeline shows more points than turns.** One extra point marked `▷` is the turn that is still running. More than that means the Grok turns could not be matched exactly to the roots, so the timeline shows one point per model call. See [What differs for Grok](#what-differs-for-grok).
- **Empty `session.sqlite-wal` and a `session.sqlite-shm` appeared in a closed session's dir.** ctxviz opened the store read-only, and SQLite needs both files to read a WAL-mode database, so it creates them when they are missing. They are harmless and Grok uses the same files. See [Privacy and security](#privacy-and-security).
- **Numbers look wrong after an agent upgrade.** Run `ctxviz doctor` and compare its store report with [`docs/grok-store-format.md`](docs/grok-store-format.md).

## Cursor CLI (deprecated)

ctxviz still reads Cursor CLI (`cursor-agent`) sessions, but the Cursor CLI is deprecated here: it gets no new work. Everything above applies to Cursor sessions too, except where this section says otherwise.

### Cursor status line

Run `ctxviz doctor` and note the `cursor dir` it reports (`~/.cursor` by default; see [Where ctxviz looks for Cursor chats](#where-ctxviz-looks-for-cursor-chats)). Edit `cli-config.json` in that dir and add a `statusLine` block (replace `<you>` with your user name):

```json
"statusLine": {
  "command": "/Users/<you>/.cargo/bin/ctxviz statusline",
  "padding": 2,
  "type": "command"
}
```

Run `ctxviz doctor` again to confirm: the Cursor status line check should print `OK:`. Then start `cursor-agent` and send one message. If the store cannot be read, a Cursor status line exits non-zero with no output, so Cursor keeps the previous text instead of showing a blank line. The header of `ctxviz snapshot` is the server-computed breakdown that Cursor's own "Context Usage" panel shows. If `snapshot` prints `no cursor-agent chats for <dir>`, there is no store for that directory yet.

### Cursor troubleshooting

- **Cursor status line is blank or stale.** Run the command by hand with a Cursor-shaped sample payload (no `schema_version`, so ctxviz takes the Cursor path) and look at stderr:

  ```sh
  echo '{"session_id":"<id>","cwd":"'"$PWD"'","model":{"display_name":"Opus"},"context_window":{"used_percentage":25,"context_window_size":200000},"render_width_chars":120}' | ctxviz statusline
  ```

  Any `ctxviz statusline: ...` message on stderr is the reason it exited non-zero.
- **`chat has no checkpoint yet`.** The chat exists but the agent has not completed a turn. Send a message and retry.

### Where ctxviz looks for Cursor chats

ctxviz resolves the Cursor config dir (the "cursor dir") in this order:

1. `$CTXVIZ_CURSOR_DIR`, when set and not blank: ctxviz's own override, for when the agent runs with a different dir than your shell;
2. else `$CURSOR_CONFIG_DIR`, when set and not blank;
3. else `$XDG_CONFIG_HOME/cursor`, when `XDG_CONFIG_HOME` is set and not blank;
4. else `~/.cursor`.

Steps 2 to 4 are how the Cursor CLI finds its own config dir. Chats are read from `chats/<md5 of workspace path>/<agentId>/store.db` in the resolved dir. A blank value counts as unset. Unlike the CLI, ctxviz rejects a relative path in any of these variables, with an error naming the variable. `ctxviz doctor` prints the dir it resolved and which variable chose it. See [`docs/store-format.md`](docs/store-format.md) for the store layout.

`ctxviz tui`, `open`, `snapshot`, `watch`, and `doctor` run from your shell and use the resolved dir only, so your shell must resolve the same dir as the agent. The status line is more forgiving: it inherits the agent's environment and gets the session id in its payload, so it looks for `chats/<md5 of cwd>/<session id>/store.db` in every candidate dir (the resolved dir first, then the other dirs that steps 1 to 4 name), and then scans each candidate's `chats/` for a chat with that exact id. It records the dir where it found the store as `cursor_dir` in `current.json`. When that recorded dir differs from the one your shell resolves, `ctxviz doctor` warns and prints the `export CTXVIZ_CURSOR_DIR=...` that fixes it.

### A separate config dir for the Cursor CLI

Cursor Desktop and the Cursor CLI both use `~/.cursor` by default. To keep the desktop app from overwriting CLI settings, you can give the CLI its own dir, usually with an alias that sets the dir only for the `cursor-agent` process:

```sh
# in your login shell profile, for example ~/.zprofile
export CURSOR_CLI_CONFIG_DIR="$HOME/cursor-cli/.cursor"

# in your aliases
alias cursor-agent='CURSOR_CONFIG_DIR=$CURSOR_CLI_CONFIG_DIR CURSOR_DATA_DIR=$CURSOR_CLI_CONFIG_DIR command cursor-agent'
```

(`CURSOR_DATA_DIR` moves only the CLI's `projects/` dir, which ctxviz does not read.) With this setup the status line still finds its store, but every other ctxviz command runs from your shell, where `CURSOR_CONFIG_DIR` is unset or names the desktop dir. Tell ctxviz where the CLI dir is:

1. Export `CTXVIZ_CURSOR_DIR` in the same login shell profile, so every shell and terminal sees it:

   ```sh
   export CTXVIZ_CURSOR_DIR="$CURSOR_CLI_CONFIG_DIR"   # or the path itself, /Users/you/cursor-cli/.cursor
   ```

2. Add the `statusLine` block from [Cursor status line](#cursor-status-line) to `cli-config.json` in the CLI dir (`/Users/you/cursor-cli/.cursor/cli-config.json` here). Each config dir has its own `cli-config.json`, so a status line configured in `~/.cursor` does not run for CLI sessions. Quit running `cursor-agent` sessions first, since the CLI can rewrite the file when it exits.
3. Kitty starts the processes of `kitty.conf` mappings, and the split windows `ctxviz open` creates, with Kitty's own environment, not your shell's. Pass the dir in the [mapping](#4-kitty-one-key-to-open-the-explorer-next-to-the-agent) with `--env`:

   ```conf
   map cmd+shift+c launch --type=background --allow-remote-control --env CTXVIZ_CURSOR_DIR=/Users/you/cursor-cli/.cursor /Users/you/.cargo/bin/ctxviz open
   ```

   `ctxviz open` then hands the dir on to the TUI split itself.
4. Open a new login shell, start `cursor-agent` and send one message, then run `ctxviz doctor`. It should print `cursor dir: /Users/you/cursor-cli/.cursor (from $CTXVIZ_CURSOR_DIR)` and an `OK:` status line check, and exit 0. Before the agent has run under the CLI dir, doctor warns that `~/.cursor/ctxviz/current.json` exists and the CLI dir has none; that warning goes away once the status line writes its own `current.json`.

### Doctor's Cursor checks

Before the Grok section, doctor checks, in order:

- **Version and environment.** The ctxviz version and commit, and `CTXVIZ_CURSOR_DIR`, `CURSOR_CONFIG_DIR`, `XDG_CONFIG_HOME`, and `CTXVIZ_STATE_DIR` as doctor sees them (`-` when unset).
- **Dirs.** The resolved cursor dir and the variable that chose it, as `cursor dir: <path> (from $CURSOR_CONFIG_DIR)`, and the state dir.
- **Status line wiring.** `<cursor dir>/cli-config.json`: a `WARN:` when the file is missing, when it has no `statusLine` block (the line prints the block to add), when `statusLine.type` is not `"command"`, or when the command does not point at this ctxviz binary (both paths are printed).
- **Other candidate dirs.** Each is listed as `other cursor dir: <path> (from <variable>)`. A `WARN:` when the status line is configured in another candidate dir's `cli-config.json` but not in the resolved one, or when another candidate dir has a `current.json` for a Cursor session that is newer than the resolved dir's (or the resolved dir has none). That can mean the agent runs under the other dir, so the line suggests `export CTXVIZ_CURSOR_DIR=<other>`. It can also mean the other file is stale, for example left by the desktop app; then starting `cursor-agent` once under the resolved dir supersedes it.
- **Chats.** The number of projects and stores under `<cursor dir>/chats` and the age of the newest store. When there is no store yet, an `INFO:` line explains that no chat has a checkpoint yet.
- **`current.json`.** The session id, its age, and whether its store exists, for the file that `open` and an unpinned `tui` use: the freshest valid one of the candidate state dirs. When more than one candidate dir holds a valid `current.json`, an `INFO:` line gives the count and the path of the one used, followed by one line per file with its session id and age; when only another candidate dir has one, an `INFO:` line names it. An `INFO:` when no candidate has a `current.json` yet, and a `WARN:` when the one in the resolved state dir is unreadable or invalid. A `WARN:` when the `cursor_dir` it records differs from the resolved dir, or when the `ctxviz_version` it records differs from this binary, each with the suggested fix.
- **Stale temp files** in the state dir, as `INFO:` (`ctxviz tui` removes them when it starts).
- **Kitty.** `OK:` inside Kitty, `INFO:` otherwise (`ctxviz open` needs Kitty).

For a Cursor store, the store report shows the meta keys, blob counts, whether the latest root passes the structural checks, and the root's fields; those field numbers are what `ctxviz/src/schema.rs` has to match. If the structural root test fails after a Cursor upgrade, the protobuf field numbers moved.

## Development

```sh
cd ctxviz
cargo build --release          # ./target/release/ctxviz
cargo test                     # unit tests plus the fixture golden test
scripts/golden-diff.sh --latest   # compare against the Python reference on a live Cursor chat
```

`scripts/context_usage.py` at the repo root is the Python reference implementation for Cursor stores and the oracle for the golden test: `ctxviz snapshot --json` on a Cursor store must match its `--json` output except for the extra `timeline` key. See [`ctxviz/README.md`](ctxviz/README.md) for the crate layout, fixtures, and verification steps, [`docs/grok-store-format.md`](docs/grok-store-format.md) for the Grok session store, and [`docs/store-format.md`](docs/store-format.md) for the Cursor chat store.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT) at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in the work by you, as defined in the Apache-2.0 license, shall be dual licensed as above, without any additional terms or conditions. See [CONTRIBUTING.md](CONTRIBUTING.md) for how to contribute.
