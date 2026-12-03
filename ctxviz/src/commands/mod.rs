//! One module per subcommand. Each exposes `Args` (clap) and
//! `run(Args) -> anyhow::Result<i32>` returning the process exit code.

pub mod doctor;
pub mod notify_test;
pub mod open;
pub mod snapshot;
pub mod statusline;
pub mod tui;
pub mod watch;

use crate::source::{grok, SourceKind};
use crate::{store, text};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Store selection flags shared by snapshot, tui, watch, doctor.
#[derive(clap::Args, Debug, Clone, Default)]
pub struct StoreArgs {
    /// Grok session id, Grok session dir, path to session.sqlite, Cursor agent
    /// id, or path to store.db (default: the newest session of the workspace).
    #[arg(long)]
    pub chat: Option<String>,
    /// Workspace whose newest session to use (default: current directory).
    #[arg(long)]
    pub cwd: Option<PathBuf>,
    /// Use the most recently written session of any source and workspace
    /// (overrides --cwd).
    #[arg(long)]
    pub latest: bool,
    /// Only consider this session source: cursor or grok (default: both).
    /// Env: CTXVIZ_SOURCE.
    #[arg(long, value_name = "SOURCE")]
    pub source: Option<statusline::SourceArg>,
}

impl StoreArgs {
    /// [`StoreArgs::resolve_selected`], printing its warning (if any) on
    /// stderr. For interactive commands only, never the status line.
    pub fn resolve(&self) -> anyhow::Result<PathBuf> {
        let sel = self.resolve_selected()?;
        if let Some(w) = &sel.warning {
            eprintln!("ctxviz: warning: {w}");
        }
        Ok(sel.path)
    }

    /// The session database to open: `--source`, else `CTXVIZ_SOURCE`, then
    /// [`select_session_noted`]. An invalid `CTXVIZ_SOURCE` is an error,
    /// except with `--chat` and no `--source` flag: an explicit `--chat` wins
    /// over the environment, so the bad value is ignored (the Kitty split
    /// launches `tui --chat <store>` with the parent's environment).
    pub fn resolve_selected(&self) -> anyhow::Result<Selected> {
        let cwd = match &self.cwd {
            Some(c) => c.clone(),
            None => std::env::current_dir()?,
        };
        let source = match self.source_kind() {
            Err(_) if self.chat.is_some() && self.source.is_none() => None,
            r => r?,
        };
        select_session_noted(&Selection {
            chat: self.chat.as_deref(),
            cwd: &cwd,
            latest: self.latest,
            source,
            source_is_flag: self.source.is_some(),
        })
    }

    /// The source filter: `--source`, else `CTXVIZ_SOURCE` (an invalid value
    /// is an error), else `None` (both sources).
    pub fn source_kind(&self) -> anyhow::Result<Option<SourceKind>> {
        match self.source {
            Some(s) => Ok(Some(s.into())),
            None => statusline::parse_source_env(std::env::var(statusline::SOURCE_ENV).ok().as_deref()),
        }
    }
}

/// What [`select_session`] picks from.
#[derive(Debug, Clone, Copy)]
pub struct Selection<'a> {
    pub chat: Option<&'a str>,
    /// The workspace: `--cwd`, else the current directory.
    pub cwd: &'a Path,
    pub latest: bool,
    /// Only this source (`--source` or `CTXVIZ_SOURCE`).
    pub source: Option<SourceKind>,
    /// Whether `source` came from the `--source` flag rather than the
    /// environment. Only a flag limits `--chat`; an inherited `CTXVIZ_SOURCE`
    /// yields to a path and only orders the lookup of an id (the Kitty split
    /// launches `tui --chat <store>` for whatever source `current.json`
    /// recorded).
    pub source_is_flag: bool,
}

/// What [`select_session_noted`] picked.
#[derive(Debug)]
pub struct Selected {
    pub path: PathBuf,
    /// Set when the Grok sessions dir scan stopped at [`MAX_SESSION_SCAN`],
    /// so a newer session may have been missed.
    pub warning: Option<String>,
}

/// A session database that selection may pick.
struct Candidate {
    path: PathBuf,
    /// See [`grok_rank_time`] and [`store::rank_time`].
    time: Option<SystemTime>,
    grok: bool,
}

/// Pick a session database across sources.
///
/// - `chat`: a path (it has a path separator, names an existing file, or
///   names a dir holding `session.sqlite` or `store.db`) is used directly;
///   anything else is a session id. `CTXVIZ_SOURCE` is a preference and a
///   `--source` flag a constraint: an id is looked up only in the flag's
///   source; with only the env, in its source first and then the other;
///   with neither, as a Grok session, then as a Cursor agent. A path whose
///   source conflicts with a `--source` flag is an error; one that conflicts
///   with `CTXVIZ_SOURCE` is used anyway (for a dir holding both databases,
///   the env source is preferred).
/// - `latest`: the most recently written session of any workspace.
/// - neither: the most recently written session of the workspace `cwd`. A
///   Grok session belongs to it when a `workspacePaths` entry of its
///   `meta.json` is the same dir (compared canonicalized); a Cursor chat when
///   it lives under the project hash of `cwd`. Only the exact dir counts, not
///   a parent or child, as in the Cursor CLI's own layout. When nothing
///   matches, the error names the workspace and suggests `--latest`, and
///   says how many Grok sessions belong to a parent or subdirectory of it
///   (and the nearest such dir, cut to [`MAX_HINT_PATH_CHARS`]). The error
///   suggests `--latest` exactly once: through the Cursor message when it is
///   given, else as a general hint. The Cursor message is left out when a
///   Grok home exists, Cursor was not asked for, and the Cursor chats dir
///   does not exist.
///
/// `source` limits every case to that source. Ranking: for Grok the latest
/// of `updatedAtMs` and the file times (see [`grok_rank_time`]), for Cursor
/// the file times (see [`store::rank_time`]); a tie, or no time at all, goes
/// to Grok.
///
/// Cursor lookup errors (no `HOME`, a bad `CURSOR_CONFIG_DIR`) are returned
/// when Cursor was asked for or no Grok home exists; otherwise they are
/// added to the "nothing found" error.
///
/// Only the first [`MAX_SESSION_SCAN`] entries of the Grok sessions dir are
/// examined. Past that cap, the Grok session `current.json` records is
/// checked directly (when it belongs to the workspace), a "nothing found"
/// error says the scan stopped and suggests `--chat <id>`, and
/// [`select_session_noted`] returns a warning with the session.
pub fn select_session(sel: &Selection<'_>) -> anyhow::Result<PathBuf> {
    select_session_noted(sel).map(|s| s.path)
}

/// [`select_session`], with a warning when the Grok scan hit its cap.
pub fn select_session_noted(sel: &Selection<'_>) -> anyhow::Result<Selected> {
    select_in(sel, grok::try_grok_dir(), crate::session::CurrentSession::read, MAX_SESSION_SCAN)
}

/// [`select_session_noted`] with the Grok home, the `current.json` reader,
/// and the scan cap given, for tests.
fn select_in(
    sel: &Selection<'_>,
    grok_dir: anyhow::Result<PathBuf>,
    current: impl FnOnce() -> Option<crate::session::CurrentSession>,
    cap: usize,
) -> anyhow::Result<Selected> {
    let grok_home = grok_dir.as_ref().ok().filter(|d| d.is_dir()).cloned();
    let cursor_fatal = sel.source == Some(SourceKind::Cursor) || grok_home.is_none();
    if let Some(chat) = sel.chat {
        return select_chat(sel, chat, &grok_dir, grok_home.is_none()).map(|path| Selected { path, warning: None });
    }
    let allows = |k: SourceKind| sel.source.is_none_or(|s| s == k);
    let ws = (!sel.latest).then(|| Workspace::new(sel.cwd));

    let mut found: Vec<Candidate> = Vec::new();
    let mut grok_total = 0;
    let mut nearby = Nearby::default();
    let mut capped = false;
    if allows(SourceKind::Grok) {
        if let Some(home) = &grok_home {
            let mut scan = grok_candidates_capped(home, ws.as_ref(), cap);
            if scan.capped {
                // The session the status line last saw may be past the cap.
                if let Some(c) = current_grok_candidate(home, current(), ws.as_ref()) {
                    if !scan.candidates.iter().any(|s| s.path == c.path) {
                        scan.candidates.push(c);
                    }
                }
            }
            found.extend(scan.candidates);
            grok_total = scan.total;
            nearby = scan.nearby;
            capped = scan.capped;
        }
    }
    let cap_msg = || {
        let dir = grok_home.as_deref().map(grok::sessions_dir).unwrap_or_default();
        format!("only the first {cap} entries of {} were examined", text::sanitize_single_line(&dir.to_string_lossy()))
    };
    let mut cursor_msg = None;
    // `no_workspace_chats` already suggests --cwd and --latest.
    let mut cursor_suggests_latest = false;
    if allows(SourceKind::Cursor) {
        match store::try_chats_dir() {
            Ok(chats) => {
                let stores = match &ws {
                    Some(_) => store::workspace_stores(&chats, sel.cwd),
                    None => store::all_stores(&chats),
                };
                found.extend(stores.into_iter().map(|p| Candidate {
                    time: store::rank_time(&p),
                    path: p,
                    grok: false,
                }));
                // A Grok user without a Cursor chats dir does not use Cursor:
                // leave the Cursor message out, so the general hint is given.
                if chats.is_dir() || cursor_fatal {
                    cursor_suggests_latest = ws.is_some();
                    cursor_msg = Some(match &ws {
                        Some(_) => store::no_workspace_chats(&chats, sel.cwd),
                        None => format!("no cursor-agent chats in {}", chats.display()),
                    });
                }
            }
            Err(e) if cursor_fatal => return Err(e),
            Err(e) => cursor_msg = Some(format!("Cursor: {e:#}")),
        }
    }
    if let Some(best) = found.into_iter().max_by_key(|c| (c.time, c.grok)) {
        let warning = capped
            .then(|| format!("{}, so a newer session may have been missed; pass --chat <id> to pick one", cap_msg()));
        return Ok(Selected { path: best.path, warning });
    }

    // Nothing found. Grok is mentioned only when a Grok home exists or Grok
    // was asked for; without one, the Cursor message leads as before.
    let grok_msg = match (&grok_dir, &grok_home) {
        _ if !allows(SourceKind::Grok) => None,
        (Ok(d), Some(_)) if grok_total > 0 && ws.is_some() => {
            Some(format!("no Grok session for workspace {} in {}", sel.cwd.display(), grok::sessions_dir(d).display()))
        }
        _ if grok_home.is_some() || sel.source == Some(SourceKind::Grok) => Some(no_grok_sessions(&grok_dir)),
        _ => None,
    };
    let nearby_msg = nearby.nearest.map(|(_, dir)| {
        let n = nearby.count;
        format!(
            "{n} Grok session{} in a parent or subdirectory of the workspace, nearest {}; cd there or pass --cwd",
            if n == 1 { " is" } else { "s are" },
            elide_middle(&text::sanitize_single_line(&dir.to_string_lossy()), MAX_HINT_PATH_CHARS)
        )
    });
    let capped_msg = capped.then(|| format!("{}; pass --chat <id> for a session past them", cap_msg()));
    let mut parts: Vec<String> = [grok_msg, capped_msg, nearby_msg, cursor_msg].into_iter().flatten().collect();
    if ws.is_some() && grok_home.is_some() && allows(SourceKind::Grok) && !cursor_suggests_latest {
        parts.push("pass --latest for the newest session of any workspace".into());
    }
    anyhow::bail!("{}", parts.join("; "))
}

/// The nearest-workspace path in the "nothing found" error is cut to this
/// many characters (a recorded path is untrusted and unbounded).
const MAX_HINT_PATH_CHARS: usize = 240;

/// `s` when it has at most `max` characters; otherwise its head and tail
/// around `...`, `max` characters in all (the tail, which names the dir, is
/// the longer part).
fn elide_middle(s: &str, max: usize) -> String {
    let n = s.chars().count();
    if n <= max {
        return s.to_owned();
    }
    let room = max.saturating_sub(3);
    let head = room / 3;
    let tail = room - head;
    let mut out: String = s.chars().take(head).collect();
    out.push_str("...");
    out.extend(s.chars().skip(n - tail));
    out
}

/// The `--chat` case of [`select_session`].
fn select_chat(
    sel: &Selection<'_>,
    chat: &str,
    grok_dir: &anyhow::Result<PathBuf>,
    grok_missing: bool,
) -> anyhow::Result<PathBuf> {
    use anyhow::{bail, Context};
    let allows = |k: SourceKind| sel.source.is_none_or(|s| s == k);
    let p = Path::new(chat);
    let has_sep = chat.contains('/') || chat.contains(std::path::MAIN_SEPARATOR);
    if p.is_file() {
        if let (Some(want), Some(kind), true) = (sel.source, db_kind(p), sel.source_is_flag) {
            if want != kind {
                bail!("{} is a {} session, but --source is {}", p.display(), source_label(kind), source_label(want));
            }
        }
        return Ok(p.to_path_buf());
    }
    if p.is_dir() {
        let dbs: Vec<PathBuf> =
            [grok::SESSION_DB, "store.db"].into_iter().map(|f| p.join(f)).filter(|f| f.is_file()).collect();
        if has_sep || !dbs.is_empty() {
            if dbs.is_empty() {
                bail!("{} has no session.sqlite or store.db", p.display());
            }
            if !sel.source_is_flag {
                return Ok(dbs.iter().find(|f| db_kind(f).is_some_and(allows)).unwrap_or(&dbs[0]).clone());
            }
            return dbs
                .into_iter()
                .find(|f| db_kind(f).is_some_and(allows))
                .with_context(|| format!("{} holds no {} session", p.display(), sel.source.map_or("", source_label)));
        }
    }
    if !text::valid_id(chat) {
        bail!("{chat:?} is neither a session file, a session dir, nor a valid session id");
    }
    // A `--source` flag limits the lookup to that source; a `CTXVIZ_SOURCE`
    // alone only says which source to try first.
    let order = match (sel.source, sel.source_is_flag) {
        (Some(s), true) => vec![s],
        (Some(SourceKind::Cursor), false) => vec![SourceKind::Cursor, SourceKind::Grok],
        _ => vec![SourceKind::Grok, SourceKind::Cursor],
    };
    let only = |k: SourceKind| order == [k];
    let mut cursor_err = None;
    for kind in order.iter().copied() {
        match kind {
            SourceKind::Grok => match grok_dir {
                Ok(dir) => {
                    if let Some(db) = grok::session_db_in(dir, chat) {
                        return Ok(db);
                    }
                }
                Err(e) if only(SourceKind::Grok) => bail!("{e:#}"),
                Err(_) => {}
            },
            SourceKind::Cursor => match store::try_store_for_agent(chat) {
                Ok(Some(db)) => return Ok(db),
                Ok(None) => {}
                Err(e) if only(SourceKind::Cursor) || grok_missing => {
                    return Err(e.context(format!("looking up Cursor agent {chat}")))
                }
                Err(e) => cursor_err = Some(format!("{e:#}")),
            },
        }
    }
    let label = if order.len() == 1 { source_label(order[0]) } else { "Grok or Cursor" };
    match cursor_err {
        Some(e) => bail!("no {label} session with id {chat} (Cursor: {e})"),
        None => bail!("no {label} session with id {chat}"),
    }
}

/// The source of a session database, by file name.
fn db_kind(p: &Path) -> Option<SourceKind> {
    match p.file_name()?.to_str()? {
        grok::SESSION_DB => Some(SourceKind::Grok),
        "store.db" => Some(SourceKind::Cursor),
        _ => None,
    }
}

fn source_label(k: SourceKind) -> &'static str {
    match k {
        SourceKind::Cursor => "Cursor",
        SourceKind::Grok => "Grok",
    }
}

fn no_grok_sessions(grok_dir: &anyhow::Result<PathBuf>) -> String {
    match grok_dir {
        Ok(d) => format!("no Grok sessions in {}", grok::sessions_dir(d).display()),
        Err(e) => format!("no Grok home ({e:#})"),
    }
}

/// A workspace dir in the forms a recorded path is compared against.
struct Workspace {
    abs: PathBuf,
    canon: Option<PathBuf>,
}

impl Workspace {
    fn new(dir: &Path) -> Workspace {
        Workspace { abs: store::abspath(dir), canon: std::fs::canonicalize(dir).ok() }
    }

    /// How many path components `p` (as recorded, made absolute) is above or
    /// below this dir, or `None` when it is neither a parent nor a child. Only
    /// the recorded and canonical forms are compared, with no file system
    /// lookups per path.
    fn distance(&self, p: &Path) -> Option<usize> {
        let p = store::abspath(p);
        let n = p.components().count();
        [Some(&self.abs), self.canon.as_ref()]
            .into_iter()
            .flatten()
            .filter(|w| **w != p && (p.starts_with(w) || w.starts_with(&p)))
            .map(|w| w.components().count().abs_diff(n))
            .min()
    }

    /// Whether `p` names this dir, exactly (canonicalized when it exists).
    fn is(&self, p: &Path) -> bool {
        if store::abspath(p) == self.abs || self.canon.as_deref() == Some(p) {
            return true;
        }
        self.canon.is_some() && std::fs::canonicalize(p).ok() == self.canon
    }
}

/// Grok sessions whose workspace is a parent or subdirectory of the
/// requested one, for the "nothing found" error.
#[derive(Default)]
struct Nearby {
    count: usize,
    /// The recorded workspace path fewest components away, with that count.
    nearest: Option<(usize, PathBuf)>,
}

/// What one pass over the Grok sessions dir finds.
#[derive(Default)]
struct GrokScan {
    /// Sessions of the workspace (all sessions without one).
    candidates: Vec<Candidate>,
    /// Sessions in all (among the dirs examined).
    total: usize,
    nearby: Nearby,
    /// The sessions dir has more than [`MAX_SESSION_SCAN`] entries; only the
    /// first that many were examined.
    capped: bool,
}

/// Most entries of the Grok sessions dir examined, so a huge or hostile dir
/// stays cheap for selection and doctor. Entries come in directory order,
/// not by time, so past the cap the newest session may be missed; no real
/// Grok home comes near it, `--chat` still opens any session, and selection
/// says when the cap was hit (see [`select_session`]).
pub(crate) const MAX_SESSION_SCAN: usize = 10_000;

/// Grok sessions under `grok_dir` (only those of `ws` when given), how many
/// sessions there are in all, and which other sessions are near `ws`. A dir
/// without `session.sqlite` is skipped. At most [`MAX_SESSION_SCAN`] entries
/// are examined.
fn grok_candidates(grok_dir: &Path, ws: Option<&Workspace>) -> GrokScan {
    grok_candidates_capped(grok_dir, ws, MAX_SESSION_SCAN)
}

fn grok_candidates_capped(grok_dir: &Path, ws: Option<&Workspace>, cap: usize) -> GrokScan {
    let mut scan = GrokScan::default();
    let Ok(rd) = std::fs::read_dir(grok::sessions_dir(grok_dir)) else { return scan };
    for (examined, dir) in rd.filter_map(|e| e.ok()).map(|e| e.path()).enumerate() {
        if examined == cap {
            scan.capped = true;
            break;
        }
        let db = dir.join(grok::SESSION_DB);
        if !db.is_file() {
            continue;
        }
        scan.total += 1;
        let meta = grok::read_session_meta(&dir);
        if let Some(ws) = ws {
            let paths = meta.as_ref().map_or(&[][..], |m| &m.workspace_paths[..]);
            if !paths.iter().any(|p| ws.is(p)) {
                let near = paths.iter().filter_map(|p| Some((ws.distance(p)?, p))).min_by_key(|(d, _)| *d);
                if let Some((d, p)) = near {
                    scan.nearby.count += 1;
                    if scan.nearby.nearest.as_ref().is_none_or(|(best, _)| d < *best) {
                        scan.nearby.nearest = Some((d, p.clone()));
                    }
                }
                continue;
            }
        }
        scan.candidates.push(Candidate { time: grok_rank_time(&db, meta.as_ref()), path: db, grok: true });
    }
    scan
}

/// The Grok session `cur` records, under `grok_dir`, when it exists and
/// belongs to `ws` (any workspace without one). A direct lookup, no scan.
fn current_grok_candidate(
    grok_dir: &Path,
    cur: Option<crate::session::CurrentSession>,
    ws: Option<&Workspace>,
) -> Option<Candidate> {
    let cur = cur.filter(|c| c.source_kind() == Some(SourceKind::Grok))?;
    let db = grok::session_db_in(grok_dir, &cur.session_id)?;
    let meta = grok::read_session_meta(db.parent()?);
    if let Some(ws) = ws {
        let paths = meta.as_ref().map_or(&[][..], |m| &m.workspace_paths[..]);
        if !paths.iter().any(|p| ws.is(p)) {
            return None;
        }
    }
    Some(Candidate { time: grok_rank_time(&db, meta.as_ref()), path: db, grok: true })
}

/// When a Grok session was last written: the latest of `updatedAtMs` from its
/// `meta.json` and [`store::rank_time`] (the database mtime, and the `-wal`
/// mtime only when the `-wal` is non-empty; never `-shm`). Grok may not bump
/// `updatedAtMs` on every write, so the file times count too. ctxviz's own
/// read-only open can create an empty `-wal` and leaves the database mtime
/// alone, so reading a session does not move it up. The `-wal` is looked up
/// beside the canonical path, where SQLite keeps it for a symlink.
fn grok_rank_time(db: &Path, meta: Option<&grok::SessionMeta>) -> Option<SystemTime> {
    let meta_time = meta.and_then(|m| m.updated_at_ms).map(|ms| UNIX_EPOCH + Duration::from_millis(ms));
    let real = std::fs::canonicalize(db).unwrap_or_else(|_| db.to_path_buf());
    meta_time.max(store::rank_time(&real))
}

/// Theme selection shared by statusline, tui, notify-test, snapshot, watch
/// (and forwarded by open).
#[derive(clap::Args, Debug, Clone, Default)]
pub struct ThemeArgs {
    /// Color theme: auto, light, dark, ansi, none, or a family
    /// (modus, catppuccin, rose-pine, tokyo-night, gruvbox, optionally
    /// suffixed -light/-dark). Env: CTXVIZ_THEME. See also --theme-file.
    #[arg(long)]
    pub theme: Option<String>,
    /// Derive the theme from a Kitty .conf (foreground, background, colorN)
    #[arg(long, value_name = "PATH", conflicts_with = "theme")]
    pub theme_file: Option<PathBuf>,
}

impl ThemeArgs {
    /// Resolve the theme (NO_COLOR, --theme-file, --theme, CTXVIZ_THEME, auto)
    /// and install it.
    pub fn init(&self) {
        crate::theme::init(crate::theme::resolve_file_or(self.theme.as_deref(), self.theme_file.as_deref()));
    }

    /// [`ThemeArgs::init`] with a terminal background probe for auto detection.
    pub fn init_with_probe(&self, probe: &dyn Fn() -> Option<crate::theme::Mode>) {
        crate::theme::init(crate::theme::resolve_file_or_probe(
            self.theme.as_deref(),
            self.theme_file.as_deref(),
            probe,
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn elide_middle_bounds_the_length() {
        assert_eq!(elide_middle("/a/b", MAX_HINT_PATH_CHARS), "/a/b");
        let long = format!("/w/{}/project", "x".repeat(500));
        let short = elide_middle(&long, MAX_HINT_PATH_CHARS);
        assert_eq!(short.chars().count(), MAX_HINT_PATH_CHARS);
        assert!(short.starts_with("/w/x") && short.ends_with("x/project") && short.contains("..."), "{short}");
        // Characters, not bytes: no split inside a multibyte character.
        let wide = "\u{e9}".repeat(300);
        assert_eq!(elide_middle(&wide, 10).chars().count(), 10);
    }

    #[test]
    fn the_grok_session_scan_stops_at_the_cap() {
        let home = std::env::temp_dir().join(format!("ctxviz-scan-cap-{}", std::process::id()));
        let sessions = grok::sessions_dir(&home);
        for i in 0..5 {
            let dir = sessions.join(format!("s{i}"));
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join(grok::SESSION_DB), b"").unwrap();
        }
        let all = grok_candidates_capped(&home, None, 5);
        assert_eq!((all.total, all.capped), (5, false));
        let some = grok_candidates_capped(&home, None, 3);
        assert_eq!((some.total, some.candidates.len(), some.capped), (3, 3, true));
        std::fs::remove_dir_all(&home).unwrap();
    }

    /// A Grok home with sessions `s0..s{n}`, each recording `ws_of(i)` as its
    /// workspace.
    fn grok_home(name: &str, n: usize, ws_of: impl Fn(usize) -> PathBuf) -> PathBuf {
        let home = std::env::temp_dir().join(format!("ctxviz-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        for i in 0..n {
            let dir = grok::sessions_dir(&home).join(format!("s{i}"));
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join(grok::SESSION_DB), b"").unwrap();
            let meta = serde_json::json!({ "workspacePaths": [ws_of(i)] });
            std::fs::write(dir.join("meta.json"), meta.to_string()).unwrap();
        }
        home
    }

    fn grok_current(id: &str) -> Option<crate::session::CurrentSession> {
        Some(crate::session::CurrentSession {
            session_id: id.into(),
            source: Some("grok".into()),
            ..Default::default()
        })
    }

    #[test]
    fn selection_past_the_scan_cap_warns_or_says_so_in_the_error() {
        let ws = std::env::temp_dir().join(format!("ctxviz-cap-ws-{}", std::process::id()));
        std::fs::create_dir_all(&ws).unwrap();
        let home = grok_home("select-cap", 5, |_| PathBuf::from("/elsewhere"));
        let sel =
            |latest| Selection { chat: None, cwd: &ws, latest, source: Some(SourceKind::Grok), source_is_flag: true };
        let run = |latest, cap, cur: Option<&str>| {
            select_in(&sel(latest), Ok(home.clone()), || cur.and_then(grok_current), cap)
        };

        // Under the cap: no warning, and the error does not mention it.
        assert!(run(true, 5, None).unwrap().warning.is_none());
        let err = format!("{:#}", run(false, 5, None).unwrap_err());
        assert!(!err.contains("were examined"), "{err}");
        // Capped and found: a session with a warning.
        let got = run(true, 3, None).unwrap();
        let w = got.warning.unwrap();
        assert!(w.contains("only the first 3 entries of") && w.contains("--chat <id>"), "{w}");
        // Capped and nothing found: the error says so and suggests --chat.
        let err = format!("{:#}", run(false, 3, None).unwrap_err());
        assert!(err.contains("only the first 3 entries of") && err.contains("pass --chat <id>"), "{err}");
        // A `--chat` id is a direct lookup, never capped.
        let chat = Selection { chat: Some("s4"), ..sel(false) };
        let got = select_in(&chat, Ok(home.clone()), || None, 0).unwrap();
        assert!(got.path.ends_with("s4/session.sqlite") && got.warning.is_none());
        std::fs::remove_dir_all(&home).unwrap();
        std::fs::remove_dir_all(&ws).unwrap();
    }

    #[test]
    fn past_the_scan_cap_the_current_json_session_is_checked_directly() {
        let ws = std::env::temp_dir().join(format!("ctxviz-cap-cur-ws-{}", std::process::id()));
        std::fs::create_dir_all(&ws).unwrap();
        // Only s3 belongs to the workspace; a cap of 0 examines no entry.
        let home = grok_home("select-cap-cur", 5, |i| if i == 3 { ws.clone() } else { PathBuf::from("/elsewhere") });
        let sel =
            Selection { chat: None, cwd: &ws, latest: false, source: Some(SourceKind::Grok), source_is_flag: true };
        let run = |cur: Option<&str>| select_in(&sel, Ok(home.clone()), || cur.and_then(grok_current), 0);
        let got = run(Some("s3")).unwrap();
        assert!(got.path.ends_with("s3/session.sqlite"), "{}", got.path.display());
        assert!(got.warning.is_some());
        // A recorded session of another workspace, a missing one, or none.
        for cur in [Some("s1"), Some("gone"), None] {
            let err = format!("{:#}", run(cur).unwrap_err());
            assert!(err.contains("only the first 0 entries"), "{cur:?}: {err}");
        }
        // A recorded Cursor session is not looked up as Grok.
        let cursor = || Some(crate::session::CurrentSession { session_id: "s3".into(), ..Default::default() });
        assert!(select_in(&sel, Ok(home.clone()), cursor, 0).is_err());
        // --latest: any workspace counts.
        let latest = Selection { latest: true, ..sel };
        let got = select_in(&latest, Ok(home.clone()), || grok_current("s1"), 0).unwrap();
        assert!(got.path.ends_with("s1/session.sqlite"));
        std::fs::remove_dir_all(&home).unwrap();
        std::fs::remove_dir_all(&ws).unwrap();
    }
}
