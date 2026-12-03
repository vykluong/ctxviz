//! Grok Build TUI backend: home dir resolution and the session reader.
//!
//! Grok 2.x runs sessions through its agent host and keeps each one in
//! `<grok home>/agent-host/sessions/<session id>/session.sqlite` (WAL mode),
//! with sidecar files (`meta.json`, `usage.json`, ...) in the same dir. The
//! database has two key/value tables:
//!
//! - `ItemTable(key, value)`: key `agentHost:sessionManifest` holds JSON
//!   whose `latestRootBlobIdHex` names the latest root; `agentHost:turnModel`
//!   and `agentHost:listingProjection` hold the model and the title.
//! - `cursorDiskKV(key, value)`: content-addressed blobs under
//!   `agentKv:blob:<sha256 hex>`.
//!
//! Root and message blobs have the same format as cursor-agent's, so the
//! decoding in [`super::cursor`] and [`crate::model::breakdown`] is reused;
//! only the location and the table access differ.

use super::{CheckpointRoot, DetailsLookup, SessionHead};
use crate::model::breakdown::{self, RootInfo};
use crate::store::{harden, value_bytes, MetaRow, MAX_BLOB_BYTES, MAX_META_BYTES};
use crate::text;
use anyhow::{bail, Context, Result};
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde::Deserialize;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// ctxviz's own override for the Grok home, for when the shell's `GROK_HOME`
/// is not the one the TUI uses.
pub const CTXVIZ_GROK_DIR_ENV: &str = "CTXVIZ_GROK_DIR";

/// The Grok TUI's own home override.
pub const GROK_HOME_ENV: &str = "GROK_HOME";

/// Where the Grok home came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GrokDirSource {
    /// `$CTXVIZ_GROK_DIR`.
    CtxvizEnv,
    /// `$GROK_HOME`.
    GrokHomeEnv,
    /// `~/.grok`.
    Home,
}

impl std::fmt::Display for GrokDirSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            GrokDirSource::CtxvizEnv => "$CTXVIZ_GROK_DIR",
            GrokDirSource::GrokHomeEnv => "$GROK_HOME",
            GrokDirSource::Home => "~/.grok",
        })
    }
}

/// A variable's value as a path, or `None` when unset, empty, or only whitespace.
fn set_path(v: Option<OsString>) -> Option<PathBuf> {
    v.filter(|v| !v.to_string_lossy().trim().is_empty()).map(PathBuf::from)
}

/// The Grok home: `$CTXVIZ_GROK_DIR`, else `$GROK_HOME`, else `~/.grok`. A
/// value that is empty or only whitespace counts as unset; a relative path is
/// an error (the status line runs in the workspace, so it would resolve
/// somewhere else). Same rules as [`crate::store::resolve_cursor_dir`].
pub fn resolve_grok_dir(
    ctxviz_env: Option<OsString>,
    grok_home: Option<OsString>,
    home: impl FnOnce() -> Result<PathBuf>,
) -> Result<(PathBuf, GrokDirSource)> {
    let (dir, source) = match (set_path(ctxviz_env), set_path(grok_home)) {
        (Some(d), _) => (d, GrokDirSource::CtxvizEnv),
        (None, Some(d)) => (d, GrokDirSource::GrokHomeEnv),
        (None, None) => (home()?.join(".grok"), GrokDirSource::Home),
    };
    if !dir.is_absolute() {
        bail!("{source} is not an absolute path: {}", dir.display());
    }
    Ok((dir, source))
}

/// [`resolve_grok_dir`] from the process environment.
pub fn try_grok_dir_with_source() -> Result<(PathBuf, GrokDirSource)> {
    resolve_grok_dir(std::env::var_os(CTXVIZ_GROK_DIR_ENV), std::env::var_os(GROK_HOME_ENV), crate::store::home)
}

/// [`try_grok_dir_with_source`] without the source.
pub fn try_grok_dir() -> Result<PathBuf> {
    Ok(try_grok_dir_with_source()?.0)
}

/// File name of a Grok session database.
pub const SESSION_DB: &str = "session.sqlite";

/// `ItemTable` key of the session manifest.
pub const MANIFEST_KEY: &str = "agentHost:sessionManifest";
/// `ItemTable` key of the turn model (`{"modelId": ...}`).
pub const TURN_MODEL_KEY: &str = "agentHost:turnModel";
/// `ItemTable` key of the session listing (`{"title": ...}`).
pub const LISTING_KEY: &str = "agentHost:listingProjection";
/// `cursorDiskKV` key prefix of a blob; the blob id (sha256 hex) follows.
pub const BLOB_PREFIX: &str = "agentKv:blob:";

/// `<grok dir>/agent-host/sessions`.
pub fn sessions_dir(grok_dir: &Path) -> PathBuf {
    grok_dir.join("agent-host").join("sessions")
}

/// `<grok dir>/agent-host/sessions/<id>/session.sqlite` when it is a file.
/// An id that is not [`text::valid_id`] finds nothing.
pub fn session_db_in(grok_dir: &Path, session_id: &str) -> Option<PathBuf> {
    if !text::valid_id(session_id) {
        return None;
    }
    Some(sessions_dir(grok_dir).join(session_id).join(SESSION_DB)).filter(|p| p.is_file())
}

/// [`session_db_in`] under the resolved Grok home; an invalid id or an
/// unusable home is an error.
pub fn try_session_db(session_id: &str) -> Result<Option<PathBuf>> {
    if !text::valid_id(session_id) {
        bail!("invalid session id {session_id:?}");
    }
    Ok(session_db_in(&try_grok_dir()?, session_id))
}

/// Whether `path` names a Grok session database (by file name; the open
/// still checks the schema).
pub fn is_session_db(path: &Path) -> bool {
    path.file_name().is_some_and(|n| n == SESSION_DB)
}

/// File name of the session sidecar that records the workspace.
pub const META_JSON: &str = "meta.json";

/// `meta.json` files larger than this are ignored (a real one is under 1 KiB).
pub const MAX_META_JSON_BYTES: u64 = 64 * 1024;

/// At most this many `workspacePaths` entries are kept.
const MAX_WORKSPACE_PATHS: usize = 16;

/// How far ahead of the local clock an `updatedAtMs` may be and still count.
pub const MAX_FUTURE_SKEW_MS: u64 = 5_000;

/// What selection uses from a session's `meta.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionMeta {
    /// `updatedAtMs`: when Grok last updated the session.
    pub updated_at_ms: Option<u64>,
    /// `workspacePaths`: the session's workspace dirs, as recorded.
    pub workspace_paths: Vec<PathBuf>,
}

/// Read `<session dir>/meta.json`, treating it as untrusted: a missing,
/// non-regular, oversized, or unparsable file gives `None`; a field of the
/// wrong type is left out; a workspace path that is empty, relative, or holds
/// a control character is dropped, and at most [`MAX_WORKSPACE_PATHS`] are
/// kept. An `updatedAtMs` more than [`MAX_FUTURE_SKEW_MS`] in the future (a
/// skewed clock or a crafted file) is dropped, not clamped to now: clamping
/// would rank the session as written "just now" on every run and pin it to
/// the top. Selection then falls back to the file times. A stamp within the
/// tolerance is kept, so a writer whose clock runs slightly ahead does not
/// lose a fresh stamp.
pub fn read_session_meta(session_dir: &Path) -> Option<SessionMeta> {
    let buf = read_sidecar(session_dir, META_JSON, MAX_META_JSON_BYTES)?;
    let v: serde_json::Value = serde_json::from_slice(&buf).ok()?;
    let now_ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).ok()?.as_millis() as u64;
    let updated_at_ms =
        v.get("updatedAtMs").and_then(|t| t.as_u64()).filter(|&t| t <= now_ms.saturating_add(MAX_FUTURE_SKEW_MS));
    let workspace_paths = v
        .get("workspacePaths")
        .and_then(|p| p.as_array())
        .into_iter()
        .flatten()
        .filter_map(|p| p.as_str())
        .filter(|s| !s.is_empty() && !s.chars().any(char::is_control))
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .take(MAX_WORKSPACE_PATHS)
        .collect();
    Some(SessionMeta { updated_at_ms, workspace_paths })
}

/// `O_NONBLOCK`, so opening a FIFO does not wait for a writer.
#[cfg(any(target_os = "linux", target_os = "android"))]
const O_NONBLOCK: i32 = 0o4000;
#[cfg(not(any(target_os = "linux", target_os = "android")))]
const O_NONBLOCK: i32 = 0x0004;

/// `O_NOFOLLOW`, so a symlink in the last path component fails the open.
/// Its value differs by Linux architecture; where it is not listed here the
/// flag is left out and only the handle checks below apply.
#[cfg(all(
    any(target_os = "linux", target_os = "android"),
    any(target_arch = "x86_64", target_arch = "x86", target_arch = "riscv64", target_arch = "s390x")
))]
const O_NOFOLLOW: i32 = 0o400000;
#[cfg(all(
    any(target_os = "linux", target_os = "android"),
    any(target_arch = "aarch64", target_arch = "arm", target_arch = "powerpc", target_arch = "powerpc64")
))]
const O_NOFOLLOW: i32 = 0o100000;
#[cfg(all(
    any(target_os = "linux", target_os = "android"),
    not(any(
        target_arch = "x86_64",
        target_arch = "x86",
        target_arch = "riscv64",
        target_arch = "s390x",
        target_arch = "aarch64",
        target_arch = "arm",
        target_arch = "powerpc",
        target_arch = "powerpc64"
    ))
))]
const O_NOFOLLOW: i32 = 0;
#[cfg(not(any(target_os = "linux", target_os = "android")))]
const O_NOFOLLOW: i32 = 0x0100;

/// `<session dir>/<name>` when it is a regular file of at most `cap` bytes;
/// `None` when missing, a symlink, not a regular file, unreadable, or larger.
/// The file is opened once (no-follow, non-blocking, so a FIFO cannot block
/// it) and the checks run on the open handle, so the bytes read are the file
/// checked.
fn read_sidecar(session_dir: &Path, name: &str, cap: u64) -> Option<Vec<u8>> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    let f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(O_NOFOLLOW | O_NONBLOCK)
        .open(session_dir.join(name))
        .ok()?;
    let md = f.metadata().ok()?;
    if !md.is_file() || md.len() > cap {
        return None;
    }
    let mut buf = Vec::new();
    f.take(cap + 1).read_to_end(&mut buf).ok()?;
    (buf.len() as u64 <= cap).then_some(buf)
}

/// File name of the per-turn usage sidecar.
pub const USAGE_JSON: &str = "usage.json";
/// File name of the sidecar listing compaction turn ids, one per line.
pub const COMPACTIONS_FILE: &str = "grok-compactions";
/// `usage.json` files larger than this are ignored (a real turn entry is
/// under 1 KiB).
pub const MAX_USAGE_JSON_BYTES: u64 = 4 * 1024 * 1024;
/// `grok-compactions` files larger than this are ignored.
pub const MAX_COMPACTIONS_BYTES: u64 = 256 * 1024;
/// At most this many turns (the latest ones) and compaction ids are kept.
pub const MAX_TURNS: usize = 10_000;

/// One `usage.json` turn, as the timeline uses it. No text from the file is
/// kept except a turn id that is [`text::valid_id`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UsageTurn {
    /// `turnNumber`, for display only: it is not used to order turns.
    pub number: u64,
    /// `turnId`, when it is a [`text::valid_id`].
    pub id: Option<String>,
    /// `endedAt` (RFC 3339) in milliseconds since the epoch.
    pub ended_at_ms: Option<u64>,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub model_calls: u64,
}

/// The turns of a `usage.json`, oldest first.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UsageTurns {
    pub turns: Vec<UsageTurn>,
    /// Every turn of the session is here: no entry was skipped, none was
    /// dropped by the [`MAX_TURNS`] cap, turn numbers start at 1 (or 0) and
    /// grow in order, and
    /// `session.turnCount` (when present) matches the entry count. Only a complete list can be matched
    /// to the roots one to one.
    pub complete: bool,
}

/// Read `<session dir>/usage.json` defensively: `None` when it is missing,
/// not a regular file, larger than [`MAX_USAGE_JSON_BYTES`], not JSON, or has
/// no `turns` array. Entries without a numeric `turnNumber` are skipped.
///
/// Order: Grok appends turns in order, and a resumed session continues the
/// numbering with the same `turnId`s (see the capture in the module docs of
/// [`crate::model::timeline`]), but turn numbers are not trusted to order or
/// identify turns. File order is kept, then, when every entry has an
/// `endedAt`, entries are stably sorted by it. A repeated `turnId` keeps its
/// last entry; entries are never merged by number. Numbers that do not
/// start at 1 (or 0) or do not grow by exactly one in the resulting order
/// (a gap, a repeat, a restart) make the list
/// incomplete (see [`UsageTurns::complete`]). Only the last
/// [`MAX_TURNS`] are kept. A field of the wrong type reads as absent
/// (counts as 0).
pub fn read_usage_turns(session_dir: &Path) -> Option<UsageTurns> {
    let buf = read_sidecar(session_dir, USAGE_JSON, MAX_USAGE_JSON_BYTES)?;
    let v: serde_json::Value = serde_json::from_slice(&buf).ok()?;
    let num = |t: &serde_json::Value, k: &str| t.get(k).and_then(serde_json::Value::as_u64).unwrap_or(0);
    let entries = v.get("turns")?.as_array()?;
    let mut turns: Vec<UsageTurn> = entries
        .iter()
        .filter_map(|t| {
            Some(UsageTurn {
                number: t.get("turnNumber")?.as_u64()?,
                id: t.get("turnId").and_then(|i| i.as_str()).filter(|i| text::valid_id(i)).map(str::to_owned),
                ended_at_ms: t.get("endedAt").and_then(|e| e.as_str()).and_then(parse_timestamp_ms),
                input_tokens: num(t, "inputTokens"),
                output_tokens: num(t, "outputTokens"),
                model_calls: num(t, "modelCalls"),
            })
        })
        .collect();
    let mut complete = turns.len() == entries.len();
    if turns.iter().all(|t| t.ended_at_ms.is_some()) {
        turns.sort_by_key(|t| t.ended_at_ms);
    }
    // Keep the last entry of a repeated turn id.
    let mut seen = std::collections::HashSet::new();
    turns.reverse();
    turns.retain(|t| t.id.as_ref().is_none_or(|id| seen.insert(id.clone())));
    turns.reverse();
    // Grok numbers turns on across a resume; a number that does not grow in
    // this order (a restart, a rewrite, a missing end time) is not trusted.
    // A gap would leave a turn's segments to shift the later turns.
    complete &= turns.windows(2).all(|w| w[0].number.checked_add(1) == Some(w[1].number));
    // Grok numbers the first turn 1: a list that starts later lost its head.
    complete &= turns.first().is_none_or(|t| t.number <= 1);
    if let Some(count) = v.get("session").and_then(|s| s.get("turnCount")).and_then(serde_json::Value::as_u64) {
        complete &= count == turns.len() as u64;
    }
    let start = turns.len().saturating_sub(MAX_TURNS);
    complete &= start == 0;
    Some(UsageTurns { turns: turns.split_off(start), complete })
}

/// Read `<session dir>/grok-compactions`: the turn ids of compactions, one
/// per line. `None` when missing, not a regular file, or larger than
/// [`MAX_COMPACTIONS_BYTES`]; lines that are not a [`text::valid_id`] are
/// skipped, and only the last (newest) [`MAX_TURNS`] ids are kept.
pub fn read_compactions(session_dir: &Path) -> Option<std::collections::HashSet<String>> {
    let buf = read_sidecar(session_dir, COMPACTIONS_FILE, MAX_COMPACTIONS_BYTES)?;
    let body = String::from_utf8_lossy(&buf);
    let ids: Vec<&str> = body.lines().map(str::trim).filter(|l| text::valid_id(l)).collect();
    let start = ids.len().saturating_sub(MAX_TURNS);
    Some(ids[start..].iter().map(|s| (*s).to_owned()).collect())
}

/// Milliseconds since the epoch for an RFC 3339 timestamp such as
/// `2026-12-03T03:13:32.585333+00:00` or `...Z`; `None` for anything else
/// (including times before 1970).
pub fn parse_timestamp_ms(s: &str) -> Option<u64> {
    let b = s.as_bytes();
    if b.len() < 20 || b.len() > 40 {
        return None;
    }
    let digits = |r: std::ops::Range<usize>| -> Option<i64> {
        let part = b.get(r)?;
        part.iter().all(u8::is_ascii_digit).then(|| part.iter().fold(0i64, |n, d| n * 10 + i64::from(d - b'0')))
    };
    let sep = |i: usize, c: &[u8]| b.get(i).is_some_and(|x| c.contains(x));
    if !(sep(4, b"-") && sep(7, b"-") && sep(10, b"Tt ") && sep(13, b":") && sep(16, b":")) {
        return None;
    }
    let (y, mo, d) = (digits(0..4)?, digits(5..7)?, digits(8..10)?);
    let (h, mi, sec) = (digits(11..13)?, digits(14..16)?, digits(17..19)?);
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) || h > 23 || mi > 59 || sec > 60 {
        return None;
    }
    let mut i = 19;
    let mut ms = 0i64;
    if sep(i, b".") {
        let start = i + 1;
        i = start;
        while b.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
        if i == start {
            return None;
        }
        let frac = &b[start..i.min(start + 3)];
        ms = frac.iter().fold(0i64, |n, d| n * 10 + i64::from(d - b'0')) * 10i64.pow(3 - frac.len() as u32);
    }
    let offset_min = match b.get(i..)? {
        [b'Z' | b'z'] => 0,
        [sign @ (b'+' | b'-'), _, _, b':', _, _] => {
            let (oh, om) = (digits(i + 1..i + 3)?, digits(i + 4..i + 6)?);
            if oh > 23 || om > 59 {
                return None;
            }
            let m = oh * 60 + om;
            if *sign == b'-' {
                -m
            } else {
                m
            }
        }
        _ => return None,
    };
    // Days from the civil date (Howard Hinnant's algorithm).
    let y = if mo <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (mo + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let secs = days * 86_400 + h * 3600 + mi * 60 + sec - offset_min * 60;
    u64::try_from(secs * 1000 + ms).ok()
}

/// The `agentHost:sessionManifest` JSON. Unknown keys are ignored.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Manifest {
    pub session_id: Option<String>,
    pub latest_root_blob_id_hex: Option<String>,
    pub created_at_ms: Option<u64>,
}

/// A row of `cursorDiskKV` under [`BLOB_PREFIX`].
#[derive(Debug, Clone)]
pub struct GrokBlobRow {
    pub rowid: i64,
    /// Blob id (the key without [`BLOB_PREFIX`]).
    pub id: String,
    /// Empty when the value exceeds [`MAX_BLOB_BYTES`].
    pub data: Vec<u8>,
}

/// Read-only access to one Grok `session.sqlite`.
pub struct GrokStore {
    pub path: PathBuf,
    conn: Connection,
}

impl GrokStore {
    /// Open with the same hardening as [`crate::store::Store::open`]:
    /// read-only, no mutex, 50 ms busy timeout, `SQLITE_DBCONFIG_DEFENSIVE`,
    /// `trusted_schema=OFF`, `query_only=1`. Fails unless `ItemTable` and
    /// `cursorDiskKV` are real tables.
    ///
    /// Open mode: first a plain `SQLITE_OPEN_READ_ONLY` open. It takes the
    /// normal WAL read locks and reads through `-wal`/`-shm`, so every query
    /// sees one committed snapshot even while Grok writes. A WAL reader needs
    /// `-wal` and `-shm` to exist or be creatable: when Grok has closed the
    /// session cleanly, neither exists and SQLite creates them next to the
    /// database (an empty `-wal` and a `-shm`). In a directory ctxviz cannot
    /// write to, that fails: the bundled SQLite reports
    /// `SQLITE_READONLY_DIRECTORY` when neither file exists, and other
    /// builds or states report `SQLITE_CANTOPEN`.
    ///
    /// Only then, and only when no `-wal` file exists, the open is retried
    /// once with `immutable=1`. That mode skips the WAL and all locking, which
    /// would give stale or torn reads while a WAL holds pages not yet
    /// checkpointed; with no `-wal` there is nothing to miss, so the main file
    /// is the whole database. When a `-wal` exists (or cannot be checked) the
    /// error is returned as is. The main file is never written in either
    /// mode (`READ_ONLY` plus `query_only`). The `read_only_dir_*` tests in
    /// `tests/grok_store.rs` check both branches against the bundled SQLite.
    ///
    /// SQLite keeps `-wal` and `-shm` beside the symlink target, not beside
    /// the link, so both opens and the `-wal` check use the canonical path
    /// (when it resolves). [`GrokStore::path`] stays the path as given.
    pub fn open(path: impl AsRef<Path>) -> Result<GrokStore> {
        let path = path.as_ref();
        let real = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        match GrokStore::open_mode(path, &real, false) {
            Err(e) if cannot_create_sidecars(&e) && wal_absent(&real) => GrokStore::open_mode(path, &real, true),
            r => r,
        }
    }

    /// The open behind [`GrokStore::open`]: opens `real` (the canonical
    /// path) and records `path`. `immutable` opens through a `file:` URI with
    /// `immutable=1`. The schema check is the first read, so an error from a
    /// `-shm` that cannot be created surfaces here.
    fn open_mode(path: &Path, real: &Path, immutable: bool) -> Result<GrokStore> {
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = if immutable {
            Connection::open_with_flags(immutable_uri(real), flags | OpenFlags::SQLITE_OPEN_URI)
        } else {
            Connection::open_with_flags(real, flags)
        }
        .with_context(|| format!("opening {}", path.display()))?;
        conn.busy_timeout(Duration::from_millis(50))?;
        harden(&conn).with_context(|| format!("hardening connection to {}", path.display()))?;
        for table in ["ItemTable", "cursorDiskKV"] {
            let kind: Option<String> = conn
                .query_row("select type from sqlite_master where name=?", [table], |r| r.get(0))
                .optional()
                .with_context(|| format!("reading schema of {}", path.display()))?;
            match kind.as_deref() {
                Some("table") => {}
                Some(other) => {
                    bail!("{}: `{table}` is a {}, not a table", path.display(), text::sanitize_single_line(other))
                }
                None => bail!("{}: no `{table}` table; not a Grok session store", path.display()),
            }
        }
        Ok(GrokStore { path: path.to_path_buf(), conn })
    }

    pub fn conn(&self) -> &Connection {
        &self.conn
    }

    /// Raw `ItemTable` value for `key`, capped at [`MAX_META_BYTES`]. A value
    /// that is neither text nor a blob (NULL, a number) counts as absent.
    pub fn item(&self, key: &str) -> Result<Option<Vec<u8>>> {
        let row = self
            .conn
            .query_row(
                "select typeof(value) in ('text', 'blob'), octet_length(value), \
                 case when octet_length(value) <= ?2 then value end \
                 from ItemTable where key=?1",
                rusqlite::params![key, MAX_META_BYTES],
                |r| Ok((r.get::<_, bool>(0)?, r.get::<_, Option<i64>>(1)?.unwrap_or(0), value_bytes(r.get_ref(2)?))),
            )
            .optional()?;
        match row {
            Some((false, _, _)) | None => Ok(None),
            Some((_, len, _)) if len > MAX_META_BYTES => bail!("{key} is {len} bytes (limit {MAX_META_BYTES})"),
            Some((_, _, data)) => Ok(Some(data)),
        }
    }

    /// `ItemTable` value for `key` parsed as JSON; `None` when absent.
    fn item_json<T: serde::de::DeserializeOwned>(&self, key: &str) -> Result<Option<T>> {
        let Some(data) = self.item(key)? else { return Ok(None) };
        // serde_json messages can quote store text: sanitize them.
        serde_json::from_slice(&data)
            .map_err(|e| {
                anyhow::anyhow!("{key} is not the expected JSON: {}", text::sanitize_single_line(&e.to_string()))
            })
            .map(Some)
    }

    /// The session manifest, or `None` when the row is missing or not text.
    /// A non-empty `latestRootBlobIdHex` that is not [`valid_blob_id`] is an
    /// error (which does not quote the value).
    pub fn manifest(&self) -> Result<Option<Manifest>> {
        let manifest: Option<Manifest> = self.item_json(MANIFEST_KEY)?;
        if let Some(id) = manifest.as_ref().and_then(|m| m.latest_root_blob_id_hex.as_deref()) {
            if !id.is_empty() && !valid_blob_id(id) {
                bail!("{MANIFEST_KEY}: latestRootBlobIdHex is not a 64-digit hex blob id");
            }
        }
        Ok(manifest)
    }

    /// Cheap probe for change detection.
    pub fn latest_root_id(&self) -> Result<Option<String>> {
        Ok(self.manifest()?.and_then(|m| m.latest_root_blob_id_hex).filter(|id| !id.is_empty()))
    }

    /// Session metadata in Cursor's [`MetaRow`] shape: id, title, model, and
    /// the latest root id; other fields stay `None`. Unreadable optional rows
    /// (title, model) are left out rather than failing the read.
    pub fn meta(&self) -> Result<MetaRow> {
        let manifest = self.manifest()?.unwrap_or_default();
        let str_field = |key: &str, field: &str| -> Option<String> {
            let v: serde_json::Value = self.item_json(key).ok()??;
            v.get(field)?.as_str().map(str::to_owned)
        };
        Ok(MetaRow {
            agent_id: manifest.session_id,
            name: str_field(LISTING_KEY, "title"),
            latest_root_blob_id: manifest.latest_root_blob_id_hex,
            last_used_model: str_field(TURN_MODEL_KEY, "modelId"),
            ..Default::default()
        })
    }

    /// Blob data by id (sha256 hex); an error when it exceeds [`MAX_BLOB_BYTES`].
    pub fn blob(&self, id: &str) -> Result<Option<Vec<u8>>> {
        let row = self
            .conn
            .query_row(
                "select octet_length(value), case when octet_length(value) <= ?2 then value end \
                 from cursorDiskKV where key=?1",
                rusqlite::params![format!("{BLOB_PREFIX}{id}"), MAX_BLOB_BYTES],
                |r| Ok((r.get::<_, Option<i64>>(0)?.unwrap_or(0), value_bytes(r.get_ref(1)?))),
            )
            .optional()?;
        match row {
            Some((len, _)) if len > MAX_BLOB_BYTES => {
                bail!("blob {} is {len} bytes (limit {MAX_BLOB_BYTES})", text::sanitize_single_line(id))
            }
            Some((_, data)) => Ok(Some(data)),
            None => Ok(None),
        }
    }

    /// Stream blob rows with `rowid > after_rowid` in rowid order. Oversized
    /// values are passed with empty `data`. Non-blob keys are skipped.
    pub fn for_each_row(&self, after_rowid: i64, mut f: impl FnMut(GrokBlobRow) -> Result<()>) -> Result<()> {
        let mut st = self.conn.prepare_cached(
            "select rowid, substr(key, ?3), case when octet_length(value) <= ?2 then value end \
             from cursorDiskKV where rowid > ?1 and substr(key, 1, ?4) = ?5 order by rowid",
        )?;
        let start = BLOB_PREFIX.len() as i64 + 1;
        let mut rows = st.query(rusqlite::params![after_rowid, MAX_BLOB_BYTES, start, start - 1, BLOB_PREFIX])?;
        while let Some(r) = rows.next()? {
            f(GrokBlobRow { rowid: r.get(0)?, id: r.get(1)?, data: value_bytes(r.get_ref(2)?) })?;
        }
        Ok(())
    }

    pub fn max_rowid(&self) -> Result<i64> {
        Ok(self.conn.query_row("select coalesce(max(rowid), 0) from cursorDiskKV", [], |r| r.get(0))?)
    }
}

/// Whether `id` is a blob id: exactly 64 hex digits (sha256), either case.
pub fn valid_blob_id(id: &str) -> bool {
    id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Whether `e` carries `SQLITE_CANTOPEN` or `SQLITE_READONLY_DIRECTORY`
/// anywhere in its chain: the two ways a WAL reader reports that it could
/// not create `-wal`/`-shm`.
fn cannot_create_sidecars(e: &anyhow::Error) -> bool {
    e.chain().any(|c| {
        matches!(c.downcast_ref::<rusqlite::Error>(), Some(rusqlite::Error::SqliteFailure(f, _))
            if f.code == rusqlite::ErrorCode::CannotOpen
                || f.extended_code == rusqlite::ffi::SQLITE_READONLY_DIRECTORY)
    })
}

/// True only when `<path>-wal` is known not to exist (an unreadable dir
/// that hides it counts as present).
fn wal_absent(path: &Path) -> bool {
    let mut wal = path.as_os_str().to_owned();
    wal.push("-wal");
    matches!(std::fs::symlink_metadata(wal), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
}

/// `file:` URI for `path` with `immutable=1`. Every byte outside the
/// unreserved set and `/` is percent-encoded, so `?`, `#`, and `%` in a
/// path cannot change the query.
fn immutable_uri(path: &Path) -> String {
    let mut uri = String::from("file:");
    for &b in path.as_os_str().as_encoded_bytes() {
        if b.is_ascii_alphanumeric() || b"-._~/".contains(&b) {
            uri.push(b as char);
        } else {
            uri.push_str(&format!("%{b:02X}"));
        }
    }
    uri.push_str("?immutable=1");
    uri
}

/// manifest -> latestRootBlobIdHex -> root blob -> full root decode.
pub fn head(store: &GrokStore) -> Result<Option<SessionHead>> {
    let meta = store.meta()?;
    let Some(root_id) = meta.latest_root_blob_id.clone().filter(|id| !id.is_empty()) else { return Ok(None) };
    let Some(root) = store.blob(&root_id)? else { return Ok(None) };
    let root = breakdown::decode_root(&root).context("decoding latest root blob")?;
    Ok(Some(SessionHead { meta, root }))
}

/// manifest -> latestRootBlobIdHex -> root blob -> field 5 only.
pub fn token_details(store: &GrokStore) -> Result<DetailsLookup> {
    let Some(root_id) = store.latest_root_id().context("reading the session manifest")? else {
        return Ok(DetailsLookup::Missing);
    };
    // As for Cursor: a root id whose blob is not visible yet is transient.
    let blob = store.blob(&root_id)?.with_context(|| format!("root blob {root_id} not visible yet"))?;
    Ok(match breakdown::token_details_only(&blob) {
        Ok(Some(td)) => DetailsLookup::Found(td),
        Ok(None) => DetailsLookup::Missing,
        Err(e) => DetailsLookup::Undecodable(e.context("decoding root token details")),
    })
}

/// Blob `id`, decoded if it is a root.
pub fn checkpoint_root(store: &GrokStore, id: &str) -> Result<Option<RootInfo>> {
    Ok(store.blob(id)?.as_deref().and_then(super::cursor::decode_checkpoint))
}

/// Field 26 of blob `id`, read without a full root decode.
pub fn root_created_at(store: &GrokStore, id: &str) -> Result<Option<u64>> {
    Ok(store.blob(id)?.as_deref().and_then(super::cursor::created_at))
}

/// Stream blobs with rowid > `after_rowid` in rowid order, decoding roots.
pub fn for_each_checkpoint(
    store: &GrokStore,
    after_rowid: i64,
    mut f: impl FnMut(i64, Option<CheckpointRoot>) -> Result<()>,
) -> Result<()> {
    store.for_each_row(after_rowid, |row| {
        let root = super::cursor::decode_checkpoint(&row.data).map(|info| CheckpointRoot { id: row.id, info });
        f(row.rowid, root)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resolve(ctxviz: Option<&str>, grok: Option<&str>) -> Result<(PathBuf, GrokDirSource)> {
        resolve_grok_dir(ctxviz.map(OsString::from), grok.map(OsString::from), || Ok(PathBuf::from("/home/u")))
    }

    #[test]
    fn grok_dir_precedence_and_blanks() {
        let ok = |c, g| resolve(c, g).unwrap();
        assert_eq!(ok(None, None), (PathBuf::from("/home/u/.grok"), GrokDirSource::Home));
        assert_eq!(ok(None, Some("/gh")), (PathBuf::from("/gh"), GrokDirSource::GrokHomeEnv));
        assert_eq!(ok(Some("/ctx"), Some("/gh")), (PathBuf::from("/ctx"), GrokDirSource::CtxvizEnv));
        // Blank values count as unset.
        assert_eq!(ok(Some(" \t"), Some("/gh")).1, GrokDirSource::GrokHomeEnv);
        assert_eq!(ok(Some(""), Some("  ")).1, GrokDirSource::Home);
        assert_eq!(GrokDirSource::CtxvizEnv.to_string(), "$CTXVIZ_GROK_DIR");
        assert_eq!(GrokDirSource::GrokHomeEnv.to_string(), "$GROK_HOME");
        assert_eq!(GrokDirSource::Home.to_string(), "~/.grok");
    }

    #[test]
    fn grok_dir_relative_is_an_error() {
        let err = resolve(Some("rel/dir"), None).unwrap_err().to_string();
        assert!(err.contains("$CTXVIZ_GROK_DIR") && err.contains("not an absolute path"), "{err}");
        let err = resolve(None, Some("grok")).unwrap_err().to_string();
        assert!(err.contains("$GROK_HOME"), "{err}");
        // A relative override is not skipped in favor of the next one.
        assert!(resolve(Some("rel"), Some("/gh")).is_err());
    }

    #[test]
    fn blob_ids_and_uris() {
        assert!(valid_blob_id(&"ab".repeat(32)));
        assert!(valid_blob_id(&"AB".repeat(32)));
        for bad in
            ["", "ab", &"ab".repeat(31), &"ab".repeat(33), &"zz".repeat(32), &format!("{}\u{1b}", "a".repeat(63))]
        {
            assert!(!valid_blob_id(bad), "{bad:?}");
        }
        assert_eq!(immutable_uri(Path::new("/a b/c?d#e%f/s.sqlite")), "file:/a%20b/c%3Fd%23e%25f/s.sqlite?immutable=1");
    }

    #[test]
    fn session_meta_is_read_defensively() {
        let root = crate::test_support::TempDir::new("grok-session-meta");
        let dir = root.path();
        let read = |s: &str| {
            std::fs::write(dir.join(META_JSON), s).unwrap();
            read_session_meta(dir)
        };
        assert_eq!(read_session_meta(dir), None);
        let m =
            read(r#"{"updatedAtMs":1796268628673,"workspacePaths":["/w/a","rel","","/w/\u001b[31m","/w/b"]}"#).unwrap();
        assert_eq!(m.updated_at_ms, Some(1796268628673));
        assert_eq!(m.workspace_paths, vec![PathBuf::from("/w/a"), PathBuf::from("/w/b")]);
        // Wrong types are left out; non-objects and garbage give defaults or None.
        let m = read(r#"{"updatedAtMs":-1,"workspacePaths":{"0":"/w"}}"#).unwrap();
        assert_eq!(m, SessionMeta::default());
        assert_eq!(read("[]").unwrap(), SessionMeta::default());
        assert_eq!(read("{"), None);
        // A stamp far in the future is dropped; the path list is capped.
        let paths: Vec<String> = (0..100).map(|i| format!("/w/{i}")).collect();
        let m = read(&serde_json::json!({"updatedAtMs": u64::MAX, "workspacePaths": paths}).to_string()).unwrap();
        assert_eq!((m.updated_at_ms, m.workspace_paths.len()), (None, MAX_WORKSPACE_PATHS));
        // A stamp a minute ahead is dropped; one a little ahead (a writer's
        // clock slightly fast) is kept.
        let now_ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64;
        assert_eq!(read(&format!(r#"{{"updatedAtMs":{}}}"#, now_ms + 60_000)).unwrap().updated_at_ms, None);
        let ahead = now_ms + 2_000;
        assert_eq!(read(&format!(r#"{{"updatedAtMs":{ahead}}}"#)).unwrap().updated_at_ms, Some(ahead));
        // Oversized: ignored even though it is valid JSON.
        let big = format!(r#"{{"workspacePaths":["/w"],"pad":"{}"}}"#, "x".repeat(MAX_META_JSON_BYTES as usize));
        assert_eq!(read(&big), None);
        // A dir named meta.json is not read.
        std::fs::remove_file(dir.join(META_JSON)).unwrap();
        std::fs::create_dir(dir.join(META_JSON)).unwrap();
        assert_eq!(read_session_meta(dir), None);
    }

    #[test]
    fn timestamps_parse_strictly() {
        assert_eq!(parse_timestamp_ms("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_timestamp_ms("2026-12-03T03:13:32.585333+00:00"), Some(1_796_267_612_585));
        assert_eq!(parse_timestamp_ms("2026-12-02T19:13:32.585-08:00"), Some(1_796_267_612_585));
        assert_eq!(parse_timestamp_ms("2000-02-29T12:00:00.5Z"), Some(951_825_600_500));
        for bad in [
            "",
            "2026-12-03",
            "2026-13-03T03:13:32Z",
            "2026-12-03T24:00:00Z",
            "2026-12-03T03:13:32",
            "2026-12-03T03:13:32.Z",
            "2026-12-03T03:13:32+0000",
            "1969-12-31T23:59:59Z",
            "2026-12-03T03:13:32Z\u{1b}[31m",
            "2026-12-03T03:13:32.\u{663}Z",
        ] {
            assert_eq!(parse_timestamp_ms(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn grok_dir_without_home_is_an_error() {
        assert!(resolve_grok_dir(None, None, || anyhow::bail!("HOME is not set")).is_err());
        let (d, s) = resolve_grok_dir(None, Some("/gh".into()), || anyhow::bail!("unused")).unwrap();
        assert_eq!((d, s), (PathBuf::from("/gh"), GrokDirSource::GrokHomeEnv));
    }
}
