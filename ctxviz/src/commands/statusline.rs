//! `ctxviz statusline`: the Cursor CLI status line command.
//!
//! Reads the payload JSON from stdin, reads the token breakdown from the
//! session's chat store (one meta row, one root blob, field 5 only), records
//! the session in `<state dir>/current.json` and prints the rows.
//!
//! Error policy (docs/plan.md):
//! - store missing, no root yet, or root without token details: render from
//!   the payload's `context_window` only, exit 0 (the row is never blank);
//! - a root blob that fails to decode (corrupt, too deeply nested, unknown
//!   wire type): log the error to stderr and render the payload-only row,
//!   exit 0, so a bad root never blanks the row;
//! - transient errors (busy, unreadable store, root id present but its blob
//!   not yet visible): for Cursor, exit 1 with empty stdout, so Cursor keeps
//!   the previous text; for Grok, which paints `[status line: exit N]` over a
//!   silent failure, log to stderr (never painted) and render the
//!   payload-only row, exit 0;
//! - a panic anywhere in the store path still yields the payload-only row.
//!
//! Source: `--source`, else `CTXVIZ_SOURCE` (an invalid value is logged and
//! ignored), else Grok when the payload has `schema_version`, else Cursor. A
//! Grok session never searches the Cursor chat dirs: [`grok_lookup`] opens
//! `<grok home>/agent-host/sessions/<session_id>/session.sqlite` and reads
//! the same fast path (manifest, latest root, token details). The row 2
//! trend reads the per-session timeline cache in the state dir for both
//! sources: each tick scans only rows past the cached `last_rowid`, never the
//! whole store; for Grok the cached roots are then grouped into turns with
//! the session's `usage.json` and `grok-compactions` (two small capped
//! reads, see [`Timeline::view`]).

use crate::kitty::{self, Band};
use crate::model::breakdown::TokenDetails;
use crate::model::timeline::{self, Timeline};
use crate::render::statusline::{self as sl, BarStyle, Layout, RenderOpts, Rows, StatusPayload, Trend, Usage};
use crate::session::CurrentSession;
use crate::source::{grok, DetailsLookup, SessionRef, SessionStore, SourceKind};
use crate::store;
#[cfg(test)]
use crate::store::Store;
use crate::text;
use anyhow::{Context, Result};
use std::io::{Read, Write};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};

/// Debug-only test hook: compiled into debug builds only, so release builds
/// ignore it. Overrides the percent used for band tracking (not the rendered
/// percent), e.g. `CTXVIZ_FORCE_PERCENT=85`.
#[cfg(debug_assertions)]
const FORCE_PERCENT_ENV: &str = "CTXVIZ_FORCE_PERCENT";

/// `CTXVIZ_NO_GIT=1`: same as `--no-git`.
pub const NO_GIT_ENV: &str = "CTXVIZ_NO_GIT";

/// Largest payload read from stdin; a longer one is rejected.
pub const MAX_PAYLOAD_BYTES: u64 = 1024 * 1024;

#[derive(clap::Args, Debug, Clone, Default)]
pub struct Args {
    #[command(flatten)]
    pub theme: super::ThemeArgs,
    /// Number of rows: 2 (default) or 1.
    #[arg(long, default_value = "2")]
    pub rows: Rows,
    /// Bar style: plain (default) or labeled (category names inside wide segments).
    #[arg(long, default_value = "plain")]
    pub bar: BarStyle,
    /// Two-row layout: wide (default; full-width bar, top-3 legend) or classic
    #[arg(long, default_value = "wide")]
    pub layout: Layout,
    /// Never run git or read `.git` in the workspace: no branch or diff
    /// segment. Env: CTXVIZ_NO_GIT=1.
    #[arg(long)]
    pub no_git: bool,
    /// Agent CLI that sent the payload: cursor or grok (default: detected from
    /// the payload, else cursor). Env: CTXVIZ_SOURCE.
    #[arg(long, value_name = "SOURCE")]
    pub source: Option<SourceArg>,
}

/// `--source` values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum SourceArg {
    Cursor,
    Grok,
}

impl From<SourceArg> for SourceKind {
    fn from(a: SourceArg) -> SourceKind {
        match a {
            SourceArg::Cursor => SourceKind::Cursor,
            SourceArg::Grok => SourceKind::Grok,
        }
    }
}

/// `CTXVIZ_SOURCE=cursor|grok`: same as `--source`, which wins over it.
pub const SOURCE_ENV: &str = "CTXVIZ_SOURCE";

/// Parse `CTXVIZ_SOURCE`: `None` when unset or blank, case-insensitive
/// `cursor`/`grok`, else an error. The status line logs the error and ignores
/// the value, so a bad env never blanks the row; session selection (`snapshot`,
/// `tui`, and the rest) fails on it, unless `--chat` is given without
/// `--source` (see [`super::StoreArgs::resolve`]). An invalid `--source` is a
/// usage error, like any other bad flag.
pub fn parse_source_env(value: Option<&str>) -> Result<Option<SourceKind>> {
    let Some(v) = value.map(str::trim).filter(|v| !v.is_empty()) else { return Ok(None) };
    [SourceKind::Cursor, SourceKind::Grok]
        .into_iter()
        .find(|k| k.as_str().eq_ignore_ascii_case(v))
        .map(Some)
        .with_context(|| format!("{SOURCE_ENV}={v:?} is not cursor or grok"))
}

/// Which source the payload is from: `flag`, else `env`, else Grok when the
/// payload carries `schema_version` ([`StatusPayload::looks_like_grok`]),
/// else Cursor. Cursor payloads also carry `transcript_path`, so that is not
/// a Grok signal.
pub fn detect_source(flag: Option<SourceKind>, env: Option<SourceKind>, p: &StatusPayload) -> SourceKind {
    flag.or(env).unwrap_or(if p.looks_like_grok() { SourceKind::Grok } else { SourceKind::Cursor })
}

/// Where the session's data was looked for, per source.
pub enum Located {
    /// [`resolve_store`]'s result: the store and the cursor dir it is in.
    Cursor(Option<(PathBuf, PathBuf)>),
    /// The resolved Grok home, the session database when it exists, the
    /// [`grok_lookup`] result, and the open store (for the trend).
    Grok { grok_dir: Option<PathBuf>, store: Option<PathBuf>, lookup: Result<Lookup>, opened: Option<SessionStore> },
}

/// Locate the session for `kind`. Cursor uses `resolve_cursor` (the Cursor
/// candidate dirs); Grok never calls it, so a Grok session never searches the
/// Cursor chat dirs. Panics in either resolver read as "not found".
pub fn locate(
    kind: SourceKind,
    p: &StatusPayload,
    resolve_cursor: impl FnOnce(&StatusPayload) -> Option<(PathBuf, PathBuf)>,
    resolve_grok_dir: impl FnOnce() -> Result<PathBuf>,
) -> Located {
    match kind {
        SourceKind::Cursor => Located::Cursor(catch_unwind(AssertUnwindSafe(|| resolve_cursor(p))).unwrap_or(None)),
        SourceKind::Grok => {
            let grok_dir = catch_unwind(AssertUnwindSafe(resolve_grok_dir)).ok().and_then(Result::ok);
            let sid = p.session_id.as_deref().filter(|s| text::valid_id(s));
            let (store, opened, lookup) = match (sid, grok_dir.as_deref()) {
                (Some(sid), Some(dir)) => catch_unwind(AssertUnwindSafe(|| grok_lookup(sid, dir))).unwrap_or((
                    None,
                    None,
                    Ok(Lookup::Missing),
                )),
                _ => (None, None, Ok(Lookup::Missing)),
            };
            Located::Grok { grok_dir, store, lookup, opened }
        }
    }
}

/// The Grok session lookup: `session_id` (already [`text::valid_id`]) under
/// `grok_dir`, and the session database when it exists. `Missing` for no
/// session, no breakdown yet, or a missing or non-directory `grok_dir`;
/// `Undecodable` for a bad record; `Err` for transient errors (busy, not a
/// Grok schema). Unlike Cursor, Grok has no "keep the previous row" exit:
/// [`row_for`] degrades a Grok `Err` to the payload-only row (exit 0) and logs
/// it to stderr, which Grok never paints. The store is returned when it
/// opened, so the trend reuses the connection.
pub fn grok_lookup(session_id: &str, grok_dir: &Path) -> (Option<PathBuf>, Option<SessionStore>, Result<Lookup>) {
    let Some(path) = grok::session_db_in(grok_dir, session_id) else { return (None, None, Ok(Lookup::Missing)) };
    match SessionStore::open_grok(&path) {
        Ok(s) => {
            let looked_up = lookup_in(&s);
            (Some(path), Some(s), looked_up)
        }
        Err(e) => (Some(path), None, Err(e)),
    }
}

/// True when `CTXVIZ_NO_GIT` is set to anything but empty, `0` or `false`.
pub fn no_git_env(value: Option<&str>) -> bool {
    value.map(str::trim).is_some_and(|v| !v.is_empty() && v != "0" && !v.eq_ignore_ascii_case("false"))
}

/// Read the whole payload, failing when it is over [`MAX_PAYLOAD_BYTES`].
pub fn read_payload(r: impl Read) -> Result<String> {
    let mut input = String::new();
    r.take(MAX_PAYLOAD_BYTES + 1).read_to_string(&mut input).context("reading payload from stdin")?;
    if input.len() as u64 > MAX_PAYLOAD_BYTES {
        anyhow::bail!("status line payload is larger than {MAX_PAYLOAD_BYTES} bytes");
    }
    Ok(input)
}

/// What `run` does with a lookup result.
#[derive(Debug)]
pub enum RowAction {
    /// Render, with the breakdown or payload-only (`None`).
    Render(Option<TokenDetails>),
    /// Print nothing and exit 1, so the agent keeps the previous row.
    KeepPrevious,
}

/// Log `ctxviz statusline: <msg>` to stderr. Unlike `eprintln!`, a broken
/// stderr is ignored instead of panicking, so the row still prints and the
/// exit code is not 101.
fn warn(msg: std::fmt::Arguments<'_>) {
    let _ = writeln!(std::io::stderr(), "ctxviz statusline: {msg}");
}

/// Map a lookup result to the row. Errors are logged to stderr. A transient
/// `Err` keeps the previous row for Cursor; for Grok, where a silent failure
/// paints `[status line: exit N]`, it degrades to the payload-only row.
pub fn row_for(kind: SourceKind, looked_up: Result<Lookup>) -> RowAction {
    match looked_up {
        Ok(Lookup::Details(td)) => RowAction::Render(Some(td)),
        Ok(Lookup::Missing) => RowAction::Render(None),
        Ok(Lookup::Undecodable(e)) => {
            warn(format_args!("{e:#}; showing the payload-only row"));
            RowAction::Render(None)
        }
        Err(e) => match kind {
            SourceKind::Cursor => {
                warn(format_args!("{e:#}"));
                RowAction::KeepPrevious
            }
            SourceKind::Grok => {
                warn(format_args!("{e:#}; showing the payload-only row"));
                RowAction::Render(None)
            }
        },
    }
}

/// What the store lookup produced.
pub enum Lookup {
    /// Breakdown from the latest root.
    Details(TokenDetails),
    /// Store or root not there (yet): payload-only row.
    Missing,
    /// The latest root blob exists but does not decode: payload-only row,
    /// with the error logged.
    Undecodable(anyhow::Error),
}

/// The session's store and the Cursor CLI config dir it was found in. For
/// each of [`store::candidate_cursor_dirs_from_env`] (the resolved dir first):
/// `<dir>/chats/<md5(abs cwd)>/<session_id>/store.db`, else the exact session
/// id under any project dir of `<dir>/chats`. Searching every candidate keeps
/// the row working when the agent's `CURSOR_CONFIG_DIR` differs from the one
/// ctxviz resolves. A direct path that exists but is not a file is still
/// returned so opening it fails as an error, not as "missing".
pub fn resolve_store(p: &StatusPayload) -> Option<(PathBuf, PathBuf)> {
    let sid = p.session_id.as_deref().filter(|s| text::valid_id(s))?;
    let project = p.work_dir().map(|cwd| store::project_hash(Path::new(cwd)));
    store::candidate_cursor_dirs_from_env().into_iter().find_map(|(dir, _)| {
        let chats = dir.join("chats");
        let direct = project.as_ref().map(|h| chats.join(h).join(sid).join("store.db")).filter(|d| d.exists());
        direct.or_else(|| store::store_for_agent_in(&chats, sid)).map(|s| (s, dir))
    })
}

/// Fast path: meta → latestRootBlobId → root blob → field 5. No tree, no timeline.
pub fn lookup(path: &Path) -> Result<Lookup> {
    lookup_in(&SessionStore::open(path)?)
}

/// [`lookup`] on an open store.
/// A dangling root id (meta and root written in separate transactions) is an
/// error, so the caller keeps the previous row.
pub fn lookup_in<'a>(store: impl Into<SessionRef<'a>>) -> Result<Lookup> {
    Ok(match store.into().token_details()? {
        DetailsLookup::Found(td) => Lookup::Details(td),
        DetailsLookup::Missing => Lookup::Missing,
        DetailsLookup::Undecodable(e) => Lookup::Undecodable(e),
    })
}

pub fn run(args: Args) -> Result<i32> {
    args.theme.init();
    // Silence the default panic message; panics are handled below.
    std::panic::set_hook(Box::new(|_| {}));
    let input = read_payload(std::io::stdin().lock())?;
    let payload = StatusPayload::parse(&input).context("status line payload is not JSON")?;

    let env_source = parse_source_env(std::env::var(SOURCE_ENV).ok().as_deref()).unwrap_or_else(|e| {
        warn(format_args!("{e:#}; ignoring it"));
        None
    });
    let kind = detect_source(args.source.map(SourceKind::from), env_source, &payload);

    let mut store = None;
    let store_path;
    let looked_up = match locate(kind, &payload, resolve_store, grok::try_grok_dir) {
        Located::Cursor(found) => {
            let (path, cursor_dir) = found.unzip();
            let looked_up = match &path {
                None => Ok(Lookup::Missing),
                Some(path) => catch_unwind(AssertUnwindSafe(|| {
                    let s = SessionStore::open(path)?;
                    let r = lookup_in(&s);
                    store = Some(s);
                    r
                }))
                .unwrap_or(Ok(Lookup::Missing)),
            };
            record_session(&payload, SessionDirs::Cursor { store: path.as_deref(), cursor_dir });
            store_path = path;
            looked_up
        }
        Located::Grok { grok_dir, store: path, lookup, opened } => {
            record_session(&payload, SessionDirs::Grok { grok_dir, store: path.as_deref() });
            store = opened;
            store_path = path;
            lookup
        }
    };

    let details = match row_for(kind, looked_up) {
        RowAction::Render(details) => details,
        RowAction::KeepPrevious => return Ok(1),
    };

    // Timeline: row 2 trend (sparkline + last delta) and band tracking. Any
    // failure only drops the trend; the rows still render.
    let usage = match &details {
        Some(td) => Usage::from_details(td, &payload),
        None => Usage::from_payload(&payload),
    };
    let (trend, band_change) = match (&store, &store_path) {
        (Some(s), Some(path)) => match catch_unwind(AssertUnwindSafe(|| timeline_extras(s, path, &usage))) {
            Ok(Ok(v)) => v,
            Ok(Err(e)) => {
                warn(format_args!("timeline: {e:#}"));
                (Trend::default(), None)
            }
            Err(_) => (Trend::default(), None),
        },
        _ => (Trend::default(), None),
    };
    drop(store);

    let no_git = args.no_git || no_git_env(std::env::var(NO_GIT_ENV).ok().as_deref());
    let opts = RenderOpts { rows: args.rows, bar: args.bar, layout: args.layout, no_git };
    let rendered = catch_unwind(|| sl::render_with(&payload, details.as_ref(), &trend, opts))
        .or_else(|_| catch_unwind(|| sl::render_with(&payload, None, &Trend::default(), opts)));
    let Ok(text) = rendered else { return Ok(1) };

    let mut out = std::io::stdout().lock();
    if writeln!(out, "{text}").and_then(|_| out.flush()).is_err() {
        return Ok(1);
    }
    drop(out);

    let _ = catch_unwind(AssertUnwindSafe(|| after_render(band_change)));
    Ok(0)
}

/// A band crossing to persist and show once the rows are printed.
pub struct BandChange {
    pub band: Band,
    timeline: Timeline,
    cache: PathBuf,
}

/// Load the timeline (extending the rowid cache), collect the row 2 trend
/// data (the last checkpoints' used tokens and compaction flags, and the last
/// delta) and detect a band crossing against `last_notified_band`.
fn timeline_extras(store: &SessionStore, store_path: &Path, usage: &Usage) -> Result<(Trend, Option<BandChange>)> {
    // The store's directory name is the agent id, also on the glob fallback.
    let agent_id = store_path
        .parent()
        .and_then(Path::file_name)
        .and_then(|s| s.to_str())
        .context("store path has no agent id dir")?;
    // No trend when the cache cannot be kept (a read-only state dir), rather
    // than a full scan on every tick.
    let Some(tl) = Timeline::load_or_scan_cached(store, agent_id)? else { return Ok((Trend::default(), None)) };
    // The shown series (Grok: one point per turn); `tl` stays the raw cache.
    let view = tl.clone().view(store);

    let start = view.checkpoints.len().saturating_sub(sl::SPARK_LEN);
    let window = &view.checkpoints[start..];
    let now_ms =
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0);
    let trend = Trend {
        values: window.iter().map(|c| c.used_tokens).collect(),
        compaction: window.iter().map(|c| c.compaction).collect(),
        delta: view.last_delta(),
        // Root field 26 (createdAt) is milliseconds since the epoch.
        duration_secs: tl.store_created_at.filter(|c| *c > 0 && *c <= now_ms).map(|c| (now_ms - c) / 1000),
    };

    // Debug-only test hook; see FORCE_PERCENT_ENV.
    #[cfg(debug_assertions)]
    let forced = std::env::var(FORCE_PERCENT_ENV).ok().and_then(|v| v.trim().parse::<f64>().ok());
    #[cfg(not(debug_assertions))]
    let forced: Option<f64> = None;
    let change = match forced.or(usage.percent) {
        Some(pct) => {
            let prev = tl.last_notified_band.and_then(Band::from_u8);
            let band = kitty::band_for(pct, prev);
            (prev != Some(band)).then(|| BandChange { band, timeline: tl, cache: timeline::cache_path(agent_id) })
        }
        None => None,
    };
    Ok((trend, change))
}

/// EXTENSION(unit 7): side effects after the rows are printed. Stdout is
/// already flushed, so nothing here delays the status line text. On a band
/// crossing: record it in the timeline cache, then color the Kitty tab.
fn after_render(change: Option<BandChange>) {
    let Some(BandChange { band, mut timeline, cache }) = change else { return };
    timeline.last_notified_band = Some(band.as_u8());
    if let Err(e) = timeline.save(&cache) {
        warn(format_args!("{e:#}"));
        return;
    }
    if let Ok(k) = kitty::detect() {
        let _ = kitty::set_tab_color(&k, band);
    }
}

/// Best effort: `<state dir>/current.json` for `ctxviz open` and the TUI,
/// with the cursor dir the store was found in. The state dir is the resolved
/// one even when the store came from another candidate dir. A Grok session
/// may get a second copy ([`crate::session::current_mirror_dir`]).
fn record_session(p: &StatusPayload, located: SessionDirs<'_>) {
    let Some(current) = current_session(p, located) else { return };
    let _ = catch_unwind(|| current.write());
}

/// What [`record_session`] records about where the session lives.
pub enum SessionDirs<'a> {
    Cursor { store: Option<&'a Path>, cursor_dir: Option<PathBuf> },
    Grok { grok_dir: Option<PathBuf>, store: Option<&'a Path> },
}

/// The [`CurrentSession`] to record; `None` without a session id. A Grok
/// session records `source: "grok"`, the resolved Grok home and its
/// `session.sqlite` when found; a Cursor one
/// leaves both unset, so its file is byte-identical to older versions.
fn current_session(p: &StatusPayload, located: SessionDirs<'_>) -> Option<CurrentSession> {
    let session_id = p.session_id.clone()?;
    let (store, cursor_dir, source, grok_dir) = match located {
        SessionDirs::Cursor { store, cursor_dir } => (store, cursor_dir, None, None),
        SessionDirs::Grok { grok_dir, store } => (store, None, Some(SourceKind::Grok.as_str().to_string()), grok_dir),
    };
    Some(CurrentSession {
        session_id,
        store: store.map(Path::to_path_buf),
        cwd: p.work_dir().map(PathBuf::from),
        kitty_window_id: std::env::var("KITTY_WINDOW_ID").ok().filter(|s| !s.is_empty()),
        model: p.model_name().map(str::to_string),
        ts: CurrentSession::now_ts(),
        cursor_dir,
        ctxviz_version: Some(crate::build_info::VERSION.to_string()),
        source,
        grok_dir,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    /// Stand-in for the binary's `Cli`, which lives in main.rs.
    #[derive(Parser)]
    #[command(name = "ctxviz")]
    enum Cli {
        Statusline(Args),
    }

    fn parse(argv: &[&str]) -> Args {
        let Cli::Statusline(a) = Cli::try_parse_from(argv).unwrap();
        a
    }

    #[test]
    fn parses_rows_and_bar() {
        let a = parse(&["ctxviz", "statusline", "--rows", "1", "--bar", "labeled", "--layout", "classic"]);
        assert_eq!((a.rows, a.bar, a.layout), (Rows::One, BarStyle::Labeled, Layout::Classic));
        let a = parse(&["ctxviz", "statusline"]);
        assert_eq!((a.rows, a.bar, a.layout), (Rows::Two, BarStyle::Plain, Layout::Wide));
        assert!(Cli::try_parse_from(["ctxviz", "statusline", "--rows", "3"]).is_err());
        assert!(!a.no_git);
        assert!(parse(&["ctxviz", "statusline", "--no-git"]).no_git);
    }

    #[test]
    fn no_git_env_values() {
        for on in ["1", "yes", "true", " 1 "] {
            assert!(no_git_env(Some(on)), "{on:?}");
        }
        for off in [None, Some(""), Some("0"), Some("false"), Some("FALSE")] {
            assert!(!no_git_env(off), "{off:?}");
        }
    }

    #[test]
    fn payload_over_one_mib_is_rejected() {
        let max = MAX_PAYLOAD_BYTES as usize;
        let ok = format!("{{\"session_id\":\"{}\"}}", "x".repeat(max - 17));
        assert_eq!(ok.len(), max);
        assert_eq!(read_payload(ok.as_bytes()).unwrap().len(), max);
        let big = format!("{{\"session_id\":\"{}\"}}", "x".repeat(max));
        let err = read_payload(big.as_bytes()).unwrap_err();
        assert!(err.to_string().contains("larger than"), "{err:#}");
        // An endless stream stops at the cap instead of growing forever.
        assert!(read_payload(std::io::repeat(b' ')).is_err());
    }

    #[test]
    fn undecodable_root_is_payload_only_not_an_error() {
        let dir = crate::test_support::TempDir::new("statusline-corrupt-root");
        let b = crate::test_support::StoreBuilder::create(&dir.join("store.db"));
        b.blob("r1", &[0x0b; 1000]);
        b.meta(&serde_json::json!({ "agentId": "abc", "latestRootBlobId": "r1" }));
        let store = Store::open(b.finish()).unwrap();
        match lookup_in(&store).unwrap() {
            Lookup::Undecodable(e) => assert!(format!("{e:#}").contains("decoding root token details"), "{e:#}"),
            Lookup::Details(_) => panic!("decoded a corrupt root"),
            Lookup::Missing => panic!("corrupt root read as missing"),
        }
        // The payload-only row (no breakdown) still renders.
        let p = StatusPayload::parse(r#"{"session_id":"abc","context_window":{"used_percentage":42}}"#).unwrap();
        let opts =
            RenderOpts { rows: Rows::default(), bar: BarStyle::default(), layout: Layout::default(), no_git: true };
        assert!(!sl::render_with(&p, None, &Trend::default(), opts).trim().is_empty());
    }

    #[test]
    fn dangling_root_is_still_transient() {
        let dir = crate::test_support::TempDir::new("statusline-dangling-root");
        let b = crate::test_support::StoreBuilder::create(&dir.join("store.db"));
        b.meta(&serde_json::json!({ "agentId": "abc", "latestRootBlobId": "r1" }));
        let store = Store::open(b.finish()).unwrap();
        assert!(lookup_in(&store).is_err());
    }

    #[test]
    fn transient_error_keeps_cursor_row_but_grok_degrades() {
        // Cursor: a dangling root is transient, so nothing prints and run exits 1.
        let dir = crate::test_support::TempDir::new("statusline-dangling-cursor");
        let b = crate::test_support::StoreBuilder::create(&dir.join("store.db"));
        b.meta(&serde_json::json!({ "agentId": "abc", "latestRootBlobId": "r1" }));
        let store = Store::open(b.finish()).unwrap();
        assert!(matches!(row_for(SourceKind::Cursor, lookup_in(&store)), RowAction::KeepPrevious));
        // Grok: the same kind of error renders the payload-only row (exit 0).
        let p = grok_payload("g1");
        let RowAction::Render(details) = row_for(SourceKind::Grok, Err(anyhow::anyhow!("store busy"))) else {
            panic!("Grok transient error kept the previous row")
        };
        assert!(details.is_none());
        let opts = RenderOpts { rows: Rows::One, bar: BarStyle::default(), layout: Layout::Classic, no_git: true };
        let out = sl::strip_ansi(&sl::render_with(&p, details.as_ref(), &Trend::default(), opts));
        assert!(out.contains("Grok 4.5") && out.contains("51.2K/256K"), "{out}");
        // Non-error results behave the same for both sources.
        for kind in [SourceKind::Cursor, SourceKind::Grok] {
            assert!(matches!(row_for(kind, Ok(Lookup::Missing)), RowAction::Render(None)));
            let bad = Lookup::Undecodable(anyhow::anyhow!("bad root"));
            assert!(matches!(row_for(kind, Ok(bad)), RowAction::Render(None)));
        }
    }

    #[test]
    fn source_flag_and_env_parse() {
        assert_eq!(parse(&["ctxviz", "statusline"]).source, None);
        assert_eq!(parse(&["ctxviz", "statusline", "--source", "grok"]).source, Some(SourceArg::Grok));
        assert_eq!(parse(&["ctxviz", "statusline", "--source", "cursor"]).source, Some(SourceArg::Cursor));
        assert!(Cli::try_parse_from(["ctxviz", "statusline", "--source", "claude"]).is_err());
        for (v, want) in [(None, None), (Some(""), None), (Some("  "), None)] {
            assert_eq!(parse_source_env(v).unwrap(), want, "{v:?}");
        }
        assert_eq!(parse_source_env(Some(" Grok ")).unwrap(), Some(SourceKind::Grok));
        assert_eq!(parse_source_env(Some("cursor")).unwrap(), Some(SourceKind::Cursor));
        let err = parse_source_env(Some("claude")).unwrap_err().to_string();
        assert!(err.contains(SOURCE_ENV) && err.contains("claude"), "{err}");
    }

    /// A Cursor payload as the Cursor CLI sends it: it carries
    /// `transcript_path`, which is not a Grok signal.
    fn cursor_payload() -> StatusPayload {
        StatusPayload::parse(
            r#"{"session_id":"abc","cwd":"/nonexistent/ctxviz-cur","version":"2026.11.20",
                "transcript_path":"/Users/u/.cursor/projects/p/agent-transcripts/abc.jsonl",
                "context_window":{"used_percentage":5,"context_window_size":300000}}"#,
        )
        .unwrap()
    }

    fn grok_payload(sid: &str) -> StatusPayload {
        StatusPayload::parse(&format!(
            r#"{{"session_id":"{sid}","cwd":"/nonexistent/ctxviz-grok","schema_version":1,
                "model":{{"display_name":"Grok 4.5"}},
                "context_window":{{"context_window_size":256000,"context_tokens":51234,"used_percentage":20}}}}"#
        ))
        .unwrap()
    }

    #[test]
    fn detection_order_flag_env_payload_default() {
        use SourceKind::{Cursor, Grok};
        let (c, g) = (cursor_payload(), grok_payload("g1"));
        assert!(c.transcript_path.is_some() && !c.looks_like_grok());
        // Default and payload detection.
        assert_eq!(detect_source(None, None, &c), Cursor);
        assert_eq!(detect_source(None, None, &g), Grok);
        assert_eq!(detect_source(None, None, &StatusPayload::default()), Cursor);
        // Env beats the payload.
        assert_eq!(detect_source(None, Some(Cursor), &g), Cursor);
        assert_eq!(detect_source(None, Some(Grok), &c), Grok);
        // The flag beats the env and the payload.
        assert_eq!(detect_source(Some(Cursor), Some(Grok), &g), Cursor);
        assert_eq!(detect_source(Some(Grok), Some(Cursor), &c), Grok);
        // An invalid env is ignored by the caller: detection falls through.
        let env = parse_source_env(Some("nope")).unwrap_or(None);
        assert_eq!((detect_source(None, env, &c), detect_source(None, env, &g)), (Cursor, Grok));
    }

    #[test]
    fn grok_never_searches_cursor_dirs_and_is_payload_only() {
        let cursor_called = std::cell::Cell::new(false);
        let resolve_cursor = |_: &StatusPayload| {
            cursor_called.set(true);
            Some((PathBuf::from("/nonexistent/s/store.db"), PathBuf::from("/nonexistent/c")))
        };
        let home = || Ok(PathBuf::from("/nonexistent/ctxviz-grok-home"));
        let p = grok_payload("0198c0de-0000-7000-8000-000000000001");
        let kind = detect_source(None, None, &p);
        match locate(kind, &p, resolve_cursor, home) {
            Located::Grok { grok_dir, lookup, .. } => {
                assert_eq!(grok_dir.as_deref(), Some(Path::new("/nonexistent/ctxviz-grok-home")));
                assert!(matches!(lookup, Ok(Lookup::Missing)));
            }
            Located::Cursor(_) => panic!("Grok payload took the Cursor path"),
        }
        assert!(!cursor_called.get());
        // An unresolvable Grok home, a panicking resolver and bad ids are all
        // "no store", never an error.
        for (sid, home_ok) in [("ok-id", false), ("../etc", true), ("a/b", true)] {
            let home = || if home_ok { Ok(PathBuf::from("/nonexistent/h")) } else { anyhow::bail!("HOME is not set") };
            let Located::Grok { lookup, .. } = locate(SourceKind::Grok, &grok_payload(sid), resolve_cursor, home)
            else {
                panic!("forced Grok took the Cursor path")
            };
            assert!(matches!(lookup, Ok(Lookup::Missing)), "{sid}");
        }
        let Located::Grok { grok_dir, .. } =
            locate(SourceKind::Grok, &p, resolve_cursor, || -> Result<PathBuf> { panic!("boom") })
        else {
            panic!()
        };
        assert_eq!(grok_dir, None);
        assert!(!cursor_called.get());
        // The payload-only row renders from the payload's own numbers.
        let opts = RenderOpts { rows: Rows::One, bar: BarStyle::default(), layout: Layout::Classic, no_git: true };
        let out = sl::strip_ansi(&sl::render_with(&p, None, &Trend::default(), opts));
        assert!(out.contains("Grok 4.5") && out.contains("51.2K/256K"), "{out}");

        // A Cursor payload (with transcript_path) still takes the Cursor path.
        let c = cursor_payload();
        let Located::Cursor(found) = locate(detect_source(None, None, &c), &c, resolve_cursor, home) else {
            panic!("Cursor payload took the Grok path")
        };
        assert!(found.is_some() && cursor_called.get());
    }

    #[test]
    fn current_session_records_source() {
        let c = cursor_payload();
        let store = PathBuf::from("/nonexistent/c/chats/h/abc/store.db");
        let cur = current_session(
            &c,
            SessionDirs::Cursor { store: Some(&store), cursor_dir: Some(PathBuf::from("/nonexistent/c")) },
        )
        .unwrap();
        assert_eq!((cur.source.as_deref(), cur.grok_dir.as_deref()), (None, None));
        let json = String::from_utf8(serde_json::to_vec_pretty(&cur).unwrap()).unwrap();
        assert!(!json.contains("\"source\"") && !json.contains("grok_dir"), "{json}");

        let g = grok_payload("g1");
        let cur =
            current_session(&g, SessionDirs::Grok { grok_dir: Some(PathBuf::from("/nonexistent/g")), store: None })
                .unwrap();
        assert_eq!((cur.source.as_deref(), cur.grok_dir.as_deref()), (Some("grok"), Some(Path::new("/nonexistent/g"))));
        assert_eq!((cur.store.as_deref(), cur.cursor_dir.as_deref()), (None, None));
        assert_eq!(cur.source_kind(), Some(SourceKind::Grok));
        // Unresolved Grok home: still marked Grok.
        let cur = current_session(&g, SessionDirs::Grok { grok_dir: None, store: None }).unwrap();
        assert_eq!((cur.source.as_deref(), cur.grok_dir), (Some("grok"), None));
        assert!(current_session(&StatusPayload::default(), SessionDirs::Grok { grok_dir: None, store: None }).is_none());
    }

    #[test]
    fn resolve_store_rejects_bad_session_ids() {
        for sid in ["..", "../../etc", "a/b", ".hidden", "a\\b", "", "x\u{1b}"] {
            let p = StatusPayload { session_id: Some(sid.into()), ..Default::default() };
            assert_eq!(resolve_store(&p), None, "{sid:?}");
        }
    }
}
