# Grok Build session store format

This page describes the parts of the Grok Build TUI session store that `ctxviz` reads, for a maintainer who has to update the reader when Grok changes. The format is undocumented. Everything here was observed with Grok Build 2.0.9 (one captured session, compacted and resumed) or is what the code in `ctxviz/src/source/grok.rs`, `ctxviz/src/model/timeline.rs`, `ctxviz/src/commands/mod.rs`, `ctxviz/src/commands/statusline.rs`, and `ctxviz/src/render/statusline.rs` does. Points that were inferred rather than observed are marked as such. When the store changes, `ctxviz doctor` shows what it looks like now.

All ids, paths, and values below are placeholders.

## Location

Each session has its own directory:

```
<grok home>/agent-host/sessions/<session id>/
    session.sqlite       the store (WAL mode)
    meta.json            workspace and update time
    usage.json           per-turn token usage
    grok-compactions     turn ids of compactions
    ...                  other sidecars and *.lock files, not read
```

- `<grok home>` is `$CTXVIZ_GROK_DIR` when set and not blank (ctxviz's own override), else `$GROK_HOME` when set and not blank, else `~/.grok`. A value that is only whitespace counts as unset. A relative path is an error rather than being skipped, because the status line runs in the workspace and would resolve it somewhere else.
- `<session id>` equals the `session_id` field of the status line payload. ctxviz only builds a path from an id that matches `[A-Za-z0-9._-]{1,128}` without a leading `.`; any other id finds nothing.
- A directory without `session.sqlite` is skipped.
- Grok 2.0.9 also writes `<grok home>/sessions/<encoded cwd>/prompt_history.jsonl` and a transcript under `<grok home>/agent-host/projects/`. ctxviz reads neither.

## session.sqlite

Two key/value tables, both `(key TEXT UNIQUE ON CONFLICT REPLACE, value BLOB)`:

| Table | Keys | Content |
| --- | --- | --- |
| `ItemTable` | `agentHost:sessionManifest` | JSON manifest (below) |
| | `agentHost:turnModel` | JSON, `modelId` is read as the model |
| | `agentHost:listingProjection` | JSON, `title` is read as the session title |
| | `agentHost:owningClientInstanceId` | JSON string, not read |
| `cursorDiskKV` | `agentKv:blob:<sha256 hex>` | content-addressed blobs |

The manifest, as captured:

```json
{"manifestVersion":1,"sessionId":"00000000-0000-4000-8000-000000000000",
 "latestRootBlobIdHex":"<64 hex digits>","origin":"host-native",
 "createdAtMs":1700000000000,"migratedBlobCount":0}
```

ctxviz reads `sessionId`, `latestRootBlobIdHex`, and `createdAtMs` and ignores unknown keys. A missing manifest row, or one that is not text or a blob, reads as "no root yet". A non-empty `latestRootBlobIdHex` that is not exactly 64 hex digits is an error. `ItemTable` values over 16 MiB and blobs over 64 MiB are refused. If `turnModel` or `listingProjection` is missing or unreadable, the field is left out and the read still succeeds.

Blobs: the root blob named by `latestRootBlobIdHex` is protobuf with the same layout as a cursor-agent root (repeated 32-byte message ids in field 1, token details in field 5, creation time in field 26; see [store-format.md](store-format.md)). Message blobs are JSON or protobuf, also as in Cursor. The decoder for Cursor stores is reused unchanged; only the table and key prefix differ. In the captured store the blob first bytes were mostly `0A` (protobuf) and `7B` (JSON), plus one empty blob. The `rowid` of `cursorDiskKV` is assumed to follow insertion order, as for Cursor's `blobs` table (inferred: the timeline scan depends on it, and it was not checked separately for Grok).

`meta.json` also carries a `latestRootBlobIdHex`, which matched the manifest once the session was idle. ctxviz uses only the manifest.

### Compaction summary message

After `/compact`, Grok replaces the message list with the system prompt, the context message (`<user_info>` and the sections), and one summary message. The summary carries no tag and no field of its own. It is recognized by its text, so the match is kept narrow. ctxviz files a message under Summarized conversation, the category of Grok's own breakdown, only when all of these hold:

1. the session is a Grok session (a Cursor chat is never reclassified, so its output still matches the Python reference);
2. the latest root's breakdown has more than 0 tokens under `summarized_conversation`;
3. the message's `role` is `user`;
4. its `content` is a plain JSON string, not a list of parts;
5. the string starts with exactly `[Previous conversation summary]: ` (33 characters, case-sensitive, with the trailing space, at offset 0, nothing trimmed);
6. it comes before the first user query, that is, before any `user` message containing `<user_query>`.

The whole string becomes one "Compaction summary" node under Summarized conversation, and no rules, skills, or other sections are carved out of it. A message that fails any check stays in the Conversation as before. The constants are `GROK_SUMMARY_PREFIX` in `ctxviz/src/model/categories.rs` and `is_grok_summary` in `ctxviz/src/model/tree.rs`.

Observed (Grok Build 2.0.9, two compacted sessions, both by a manual `/compact`): the summary was the third message, `{"role":"user","content":"[Previous conversation summary]: Summary:..."}`, right after the context message, and later prompts were appended after it. A typed prompt was stored as a list with one text part, `<timestamp>...</timestamp>` followed by `<user_query>...</user_query>`, so text the user types cannot take the summary's shape. In one session the latest root's breakdown had 623 tokens under `summarized_conversation` for a summary of 2,271 characters. In the other, every root written after the compaction (including those of the next turn) still carried the breakdown from before it, with 0 summary tokens; that is why check 2 exists, since the category would otherwise show 0 with the summary under it, and the snapshot text hides a category of 0.

Unverified:

- The prefix and shape for an automatic compaction (at the context threshold), for a headless session, and for any Grok version other than 2.0.9.
- Whether a second compaction replaces the first summary or adds another one. Every message that passes the checks is filed as a summary.
- Whether the prefix is localized or configurable.
- When exactly Grok refreshes the breakdown after a compaction.

If Grok changes any of this, the summary simply shows under Conversation again; nothing fails.

## Opening the store

`GrokStore::open` opens the database the same way as a Cursor store: `SQLITE_OPEN_READ_ONLY`, no mutex, a 50 ms busy timeout, `SQLITE_DBCONFIG_DEFENSIVE`, `trusted_schema=OFF`, and `query_only=1`. The open fails unless `ItemTable` and `cursorDiskKV` are real tables. The main file is never written.

The first attempt is a plain read-only open. It takes the normal WAL read locks and reads through `-wal` and `-shm`, so every query sees one committed snapshot while Grok writes. A WAL reader needs `-wal` and `-shm` to exist or be creatable. When Grok closed the session cleanly neither exists, so SQLite creates an empty `-wal` and a `-shm` beside the database. That is a visible side effect of reading, and the reason session ranking ignores an empty `-wal` (see below).

If the directory is not writable, that open fails with `SQLITE_READONLY_DIRECTORY` or `SQLITE_CANTOPEN`. Only then, and only when no `-wal` file exists, ctxviz retries once with a `file:` URI and `immutable=1`. Immutable mode skips the WAL and all locking, which would give stale or torn reads while the WAL holds pages not yet checkpointed. With no `-wal` there is nothing to miss. When a `-wal` exists, or its presence cannot be checked, the original error is returned. Both opens and the `-wal` check use the canonical path, because SQLite keeps `-wal` and `-shm` beside a symlink's target.

The capture confirmed the problem this solves: opening the live file with `?mode=ro` failed with `SQLITE_CANTOPEN` while Grok had it open.

## Sidecars

Each sidecar is opened once with no-follow and non-blocking flags, and the checks run on the open handle. A FIFO, a directory, an unreadable file, or a file over the cap is treated as missing. A symlink is treated as missing only where ctxviz defines `O_NOFOLLOW` for the platform (macOS and the other non-Linux Unix targets, and Linux on x86, x86_64, riscv64, s390x, arm, aarch64, powerpc, and powerpc64); on another Linux architecture the flag is left out, so a symlink to a regular file within the cap is followed and read. A missing or bad sidecar never fails a command; it only degrades selection or the timeline.

### meta.json (cap 64 KiB)

| Field | Type | Use |
| --- | --- | --- |
| `workspacePaths` | array of strings | which workspace the session belongs to |
| `updatedAtMs` | integer, ms since the epoch | ranking |

Other keys seen (`schemaVersion`, `sessionId`, `origin`, `createdAtMs`, `title`, `isArchived`, `latestRootBlobIdHex`) are not read.

- Missing, oversized, or not JSON: no metadata. The session then matches no workspace and ranks by its file times.
- A field of the wrong type is left out.
- A workspace path that is empty, relative, or holds a control character is dropped. At most 16 are kept.
- An `updatedAtMs` more than 5 seconds ahead of the local clock is dropped (not clamped, which would pin the session to the top). A stamp up to 5 seconds ahead is kept.

### usage.json (cap 4 MiB)

```json
{"session": {"turnCount": 2, "...": 0},
 "turns": [
   {"turnNumber": 1, "turnId": "<id>", "endedAt": "2026-01-01T00:00:00.000000+00:00",
    "inputTokens": 1000, "outputTokens": 100, "modelCalls": 1, "...": 0}
 ]}
```

| Field | Type | Use |
| --- | --- | --- |
| `turns[].turnNumber` | integer | display; entries without one, or with a value that is not a non-negative integer, are skipped |
| `turns[].turnId` | string | matched against `grok-compactions`; kept only if it is a valid id |
| `turns[].endedAt` | RFC 3339 string with `Z`, `z`, `+hh:mm`, or `-hh:mm`, and `T`, `t`, or a space between date and time | ordering and display |
| `turns[].inputTokens`, `outputTokens`, `modelCalls` | integers | alignment; size estimate when roots have no usage |
| `session.turnCount` | integer | completeness check |

- Missing, oversized, not JSON, or without a `turns` array: no turns.
- A wrong-typed `inputTokens`, `outputTokens`, or `modelCalls` counts as 0, and a wrong-typed `session.turnCount` is ignored. A wrong-typed `turnNumber` skips the entry, which makes the list incomplete.
- File order is kept. When every entry has an `endedAt`, entries are stably sorted by it. Turn numbers are never used to order or merge entries. A repeated `turnId` keeps its last entry. Only the last 10,000 turns are kept.
- The list is complete only when no entry was skipped or cut, numbers start at 0 or 1 and grow by exactly one from entry to entry in the final order (a gap, repeat, or restart makes it incomplete), and `session.turnCount` (when present) equals the entry count. Only a complete list is aligned to roots.

Observed: a resumed session continues the numbering (turns 1, 2, 3, then 4 after the resume) with stable `turnId`s and growing `endedAt`, and `session.turnCount` counts every turn. A compaction is a turn entry with `modelCalls` 0 and all token counts 0.

### grok-compactions (cap 256 KiB)

Plain text, one turn id per line, the ids of compaction turns. Lines that are not valid ids are skipped, and only the last 10,000 are kept. Missing or unreadable: no turn is flagged as a compaction by id. Observed: Grok's `grok-session-tally` still reported `"compactions":0` after a `/compact`, so ctxviz does not use it.

## Status line payload

A payload is treated as Grok when its `schema_version` is a non-negative integer (observed as 1; a value of another type, such as a string or a negative number, is ignored and the payload counts as Cursor), unless `--source` or `CTXVIZ_SOURCE` says otherwise. `transcript_path` is absent from Grok 2.0.9 payloads, but Cursor sends it too, so it is not used as a signal. A Grok payload never makes ctxviz search the Cursor chat dirs.

Fields ctxviz uses from a Grok payload:

| Field | Use |
| --- | --- |
| `session_id` | locates `<grok home>/agent-host/sessions/<id>/session.sqlite` |
| `cwd`, else `workspace.current_dir` | workspace dir (git branch, `current.json`) |
| `model.display_name`, else `model.id` | model label |
| `effort.level` | shown with the model |
| `context_window.context_window_size` | window size when the store has none |
| `context_window.context_tokens` | used tokens for the payload-only row |
| `context_window.used_percentage`, `remaining_percentage` | fallback when `context_tokens` is absent |

When the store has a root with token details, the row uses the root's used tokens and categories instead of the payload numbers. `context_tokens` and the percentages are absent until the first turn finishes. In the capture `context_tokens` equaled the last turn's input plus output tokens. `workspace.branch`, `workspace.repo_root`, `cost.total_cost_usd`, and `auto_compact_threshold_percent` are parsed when present but were absent from every captured payload.

## Timeline

Grok is assumed to write a new root per step, with the same usage and a growing message list, so the raw root series repeats each model call (unverified: this is the code's model of the store, see [Known gaps](#known-gaps-and-unverified-points)). Roots carry no turn id and no time of their own (field 26 is the session's creation time), so roots and turns are matched by count and then checked against each turn's token totals.

1. The raw scan (cached per session in the state dir) skips roots without usage and roots whose (message count, used tokens) pair was already seen, as for Cursor.
2. `grok_segments` collapses that into one segment per model call: a run of roots with the same used tokens and no drop in message count becomes its last root. A drop in message count starts a new segment flagged as a compaction (`/compact` replaces the history while usage stays; this is the code's model of compaction, and the capture showed usage staying at about the same size after `/compact`).
3. `align_turns` matches complete `usage.json` turns to segments, oldest first. A compaction turn (its id is in `grok-compactions`) takes one compaction segment. Any other turn takes one segment per model call, none of them a compaction, and its `inputTokens + outputTokens` must equal the sum of those segments' used tokens exactly (the rule in force; there is no tolerance). The capture is why: a root's used tokens were its own call's input plus output. Turn 1 (one call) recorded 29462 + 296 = 29758, the root's used tokens; turn 4 recorded 30147 + 138 = 30285, likewise; turn 2 (two calls) recorded 59787 + 145 = 59932 = 29914 + 30018, its two segments. The check catches merged segments whose counts cancel out (two equal-usage calls merged into one segment, with the next turn's segment taken in its place), because the merged call is missing from the sum. A compaction turn records zero tokens and is not checked. A turn with no calls that is not a compaction takes none. The first segment cannot be flagged (no earlier root), so a compaction turn there is taken on the turn's word. Each matched checkpoint carries its turn number and end time.
4. Segments left over after the last turn belong to a turn that is still running: Grok writes roots as the turn goes and its `usage.json` entry when it ends (the entries carry `endedAt`). They become one provisional checkpoint, the newest leftover segment, with `in_progress` set and no turn number or end time, placed after the matched turns. One leftover segment is always taken, including a compaction whose entry has not landed (it keeps its compaction flag). Two or more are taken only when none of them is a compaction and at least one turn was matched before them: the exact token check on the matched turns is the evidence that `usage.json` is in step with the roots, and one running turn does not contain a compaction. Otherwise the match fails as a whole. When the turn ends and its entry lands, the same segments are matched as that turn and the provisional point is gone.

`in_progress` exists only in the view (the TUI, `snapshot --json`, `watch --json`, and the status line trend, which counts the point like any other). It is never written to the timeline cache, and it is left out of the JSON when false.

Fallbacks: when the match fails (a turn's calls or tokens do not agree with its segments, the turns need more segments than exist, or the leftover segments do not qualify as a running turn), `usage.json` is missing, malformed, or incomplete, or the cache was trimmed, the collapsed segment series is shown, with compactions from message-count drops and no `in_progress` point. When no root carries usage at all, checkpoints are built from `usage.json` alone: input plus output divided by model calls (exact for a one-call turn, an estimate otherwise), a compaction turn with `modelCalls` 0 keeps the previous size (a compaction turn with calls is sized like any other turn), another turn with no calls is skipped, and there are no categories.

## Session selection

Used by `snapshot`, `tui`, `watch`, and `doctor` without `--chat`.

- A Grok session belongs to the workspace when one of its `workspacePaths` names the same dir (compared as recorded and canonicalized). A parent or child does not count. When nothing matches, the error suggests `--latest` once, counts the Grok sessions in a parent or subdirectory of the workspace, and names the nearest one (sanitized, cut to 240 characters).
- `--latest` takes every session of any workspace.
- Rank: for a Grok session, the later of `updatedAtMs` and the file times; for a Cursor chat, the file times. The file time is the database mtime, or the `-wal` mtime when the `-wal` is newer and not empty. An empty `-wal` (which ctxviz's own open can create) and `-shm` are ignored, so reading a session does not move it up. A tie, or no time at all, goes to Grok.
- `--chat` takes a Grok session id, a session dir, or a path to `session.sqlite`; a bare id is looked up as a Grok session first, then as a Cursor agent.

## Known gaps and unverified points

- Observed with one Grok Build version (2.0.9) and one captured session on macOS. Linux was not captured.
- The root sequence was read from copies of two captured stores (both idle): several roots per model call with the same used tokens and a growing message list, and `/compact` as a drop in message count (9 to 3, and 12 to 4) with the used tokens unchanged. A store was never read while a turn was running. The provisional point was checked on synthetic stores and on a copy of a captured store cut back to the middle of a three-call turn, with that turn's `usage.json` entry removed. So the order in which Grok writes a running turn's roots and its `usage.json` entry is inferred from the finished files, not observed.
- If `usage.json` stopped receiving entries while turns went on, every later model call would be folded into the one provisional point; nothing in the files distinguishes that from a long turn.
- `cursorDiskKV` `rowid` order matching insertion order is assumed, not verified.
- Whether Grok always bumps `updatedAtMs` on a write is unknown, which is why ranking also uses the file times.
- Headless sessions (with `grok-headless` and `grok-trust-headless` sidecars) were seen in the listing but not tested.
- `data.sqlite` under `agent-host/` and the `projects/` transcripts were not examined for content ctxviz could use.
- A session open in two Grok processes at once, or one with a very long history (more than 10,000 turns), was not tested.
