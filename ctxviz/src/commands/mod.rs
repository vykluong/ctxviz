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

/// Store selection flags shared by snapshot, tui, watch, doctor.
#[derive(clap::Args, Debug, Clone, Default)]
pub struct StoreArgs {
    /// Grok session id, Grok session dir, path to session.sqlite, Cursor agent
    /// id, or path to store.db (default: see --source).
    #[arg(long)]
    pub chat: Option<String>,
    /// Workspace whose latest Cursor chat to use (default: current directory).
    #[arg(long)]
    pub cwd: Option<PathBuf>,
    /// Use the most recently written session of any source and workspace
    /// (overrides --cwd).
    #[arg(long)]
    pub latest: bool,
    /// Session source: cursor or grok (default: grok when the Grok home has
    /// sessions, else cursor). Env: CTXVIZ_SOURCE.
    #[arg(long, value_name = "SOURCE")]
    pub source: Option<statusline::SourceArg>,
}

impl StoreArgs {
    /// The session database to open: `--source`, else `CTXVIZ_SOURCE` (an
    /// invalid value is an error here), then [`select_session`].
    pub fn resolve(&self) -> anyhow::Result<PathBuf> {
        let cwd = match &self.cwd {
            Some(c) => c.clone(),
            None => std::env::current_dir()?,
        };
        let source = match self.source {
            Some(s) => Some(s.into()),
            None => statusline::parse_source_env(std::env::var(statusline::SOURCE_ENV).ok().as_deref())?,
        };
        let sel = Selection {
            chat: self.chat.as_deref(),
            cwd: &cwd,
            cwd_given: self.cwd.is_some(),
            latest: self.latest,
            source,
        };
        select_session(&sel)
    }
}

/// What [`select_session`] picks from.
#[derive(Debug, Clone, Copy)]
pub struct Selection<'a> {
    pub chat: Option<&'a str>,
    pub cwd: &'a Path,
    /// `--cwd` was passed: a Cursor workspace selector, so with no source
    /// given it selects Cursor.
    pub cwd_given: bool,
    pub latest: bool,
    pub source: Option<SourceKind>,
}

/// Pick a session database across sources.
///
/// - `chat`: an existing file is used as is; a dir holding `session.sqlite`
///   (or `store.db`) means that file; otherwise a valid id is looked up as a
///   Grok session, then as a Cursor agent (only the one `source` when set).
/// - `latest`: the most recently written session of the allowed sources.
/// - neither: Grok's newest session when `source` is Grok, or when no source
///   and no `--cwd` is given and the Grok home has sessions; else the newest
///   Cursor chat for `cwd`.
pub fn select_session(sel: &Selection<'_>) -> anyhow::Result<PathBuf> {
    use anyhow::{bail, Context};
    let allows = |k: SourceKind| sel.source.is_none_or(|s| s == k);
    let grok_dir = grok::try_grok_dir();

    if let Some(chat) = sel.chat {
        let p = Path::new(chat);
        if p.is_file() {
            return Ok(p.to_path_buf());
        }
        if p.is_dir() {
            return [grok::SESSION_DB, "store.db"]
                .into_iter()
                .map(|f| p.join(f))
                .find(|f| f.is_file())
                .with_context(|| format!("{} has no session.sqlite or store.db", p.display()));
        }
        if !text::valid_id(chat) {
            bail!("{chat:?} is neither a session file, a session dir, nor a valid session id");
        }
        if allows(SourceKind::Grok) {
            match &grok_dir {
                Ok(dir) => {
                    if let Some(db) = grok::session_db_in(dir, chat) {
                        return Ok(db);
                    }
                }
                Err(e) if sel.source == Some(SourceKind::Grok) => return Err(anyhow::anyhow!("{e:#}")),
                Err(_) => {}
            }
        }
        if allows(SourceKind::Cursor) {
            if let Some(db) = store::try_store_for_agent(chat).ok().flatten() {
                return Ok(db);
            }
        }
        bail!("no {} session with id {chat}", sel.source.map_or("Grok or Cursor", source_label));
    }

    let newest_grok = || grok_dir.as_ref().ok().and_then(|d| newest_grok_session(d));
    if sel.latest {
        let grok = allows(SourceKind::Grok).then(newest_grok).flatten();
        let cursor = allows(SourceKind::Cursor).then(|| store::find_store(None, sel.cwd, true));
        let cursor_err = match &cursor {
            Some(Err(e)) => Some(format!("{e:#}")),
            _ => None,
        };
        let cursor = cursor.and_then(Result::ok);
        return [grok, cursor].into_iter().flatten().max_by_key(|p| store::last_write(p).latest()).with_context(|| {
            let grok_msg = allows(SourceKind::Grok).then(|| no_grok_sessions(&grok_dir));
            [grok_msg, cursor_err].into_iter().flatten().collect::<Vec<_>>().join("; ")
        });
    }
    match sel.source {
        Some(SourceKind::Grok) => newest_grok().with_context(|| no_grok_sessions(&grok_dir)),
        Some(SourceKind::Cursor) => store::find_store(None, sel.cwd, false),
        None if sel.cwd_given => store::find_store(None, sel.cwd, false),
        None => match newest_grok() {
            Some(p) => Ok(p),
            None => store::find_store(None, sel.cwd, false).with_context(|| no_grok_sessions(&grok_dir)),
        },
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

/// The most recently written `<grok dir>/agent-host/sessions/*/session.sqlite`.
pub fn newest_grok_session(grok_dir: &Path) -> Option<PathBuf> {
    std::fs::read_dir(grok::sessions_dir(grok_dir))
        .ok()?
        .filter_map(|e| e.ok())
        .map(|e| e.path().join(grok::SESSION_DB))
        .filter(|p| p.is_file())
        .max_by_key(|p| store::last_write(p).latest())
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
