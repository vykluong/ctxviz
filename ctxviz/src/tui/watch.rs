//! Change detection thread: every 250 ms compare the store's write stamp;
//! on change probe `latestRootBlobId` and rebuild the Snapshot only when it
//! moved. Unpinned (no `--chat`), it also follows `current.json` once a second
//! (only sessions of the `--source` filter, when given).

use crate::model::snapshot::{Snapshot, SnapshotOptions};
use crate::session::CurrentSession;
use crate::source::{grok, SessionStore, SourceKind};
use crate::store::{self, WriteStamp};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::time::{Duration, Instant};

pub const POLL: Duration = Duration::from_millis(250);
pub const FOLLOW_POLL: Duration = Duration::from_secs(1);

#[derive(Debug)]
pub enum WatchEvent {
    Snapshot(Box<Snapshot>),
    /// Errors are reported and the thread keeps polling.
    Error(String),
    /// Unpinned mode: `current.json` now points at this store.
    Switched(PathBuf),
}

/// Store an unpinned TUI should show: `current.json`'s store (for a Grok
/// session without one, its id under the Grok home). When that session is
/// gone, the newest session of the workspace `current.json` records (none
/// when it records no workspace), never one of another project. Without a
/// `current.json` (the status line has not run yet), the most recently
/// written session of any source and workspace. `CTXVIZ_SOURCE` narrows both;
/// an invalid value means no store.
pub fn followed_store() -> Option<PathBuf> {
    try_followed_store().ok()
}

/// [`followed_store`], with the reason when there is none (an invalid
/// `CTXVIZ_SOURCE` is one).
pub fn try_followed_store() -> Result<PathBuf, String> {
    let source = crate::commands::statusline::parse_source_env(
        std::env::var(crate::commands::statusline::SOURCE_ENV).ok().as_deref(),
    )
    .map_err(|e| format!("{e:#}"))?;
    try_followed_store_for(source)
}

/// [`try_followed_store`] for an explicit source filter (`tui --source`).
/// A `current.json` session of another source is treated like a gone one:
/// the newest session of `source` in its workspace.
pub fn try_followed_store_for(source: Option<SourceKind>) -> Result<PathBuf, String> {
    let select = |cwd: &Path, latest: bool| {
        let sel = crate::commands::Selection { chat: None, cwd, latest, source, source_is_flag: false };
        crate::commands::select_session(&sel).map_err(|e| format!("{e:#}"))
    };
    if let Some(cur) = CurrentSession::read() {
        let id = crate::text::sanitize_single_line(&cur.session_id);
        let why = if follows(&cur, source) {
            let grok_db = || {
                let dir = cur.grok_dir.clone().or_else(|| grok::try_grok_dir().ok())?;
                grok::session_db_in(&dir, &cur.session_id)
            };
            let found = match cur.store.clone().filter(|p| p.is_file()) {
                Some(p) => Some(p),
                None if cur.source_kind() == Some(SourceKind::Grok) => grok_db(),
                None => None,
            };
            if let Some(p) = found {
                return Ok(p);
            }
            format!("the session in current.json ({id}) is gone")
        } else {
            let want = source.map_or("", SourceKind::as_str);
            format!("the session in current.json ({id}) is not a {want} session")
        };
        return match cur.cwd.as_deref() {
            Some(cwd) => select(cwd, false).map_err(|e| format!("{why}: {e}")),
            None => Err(format!("{why}, and current.json records no workspace to pick another session from")),
        };
    }
    select(&std::env::current_dir().unwrap_or_default(), true).map_err(|e| format!("no session found: {e}"))
}

/// Whether an unpinned TUI restricted to `source` follows `cur`.
fn follows(cur: &CurrentSession, source: Option<SourceKind>) -> bool {
    source.is_none_or(|s| cur.source_kind() == Some(s))
}

/// Spawn the watcher. `Some(store)` pins it; `None` follows `current.json`,
/// only sessions of `source` when given (ignored when pinned). The first
/// Snapshot is sent immediately. The thread exits when the receiver is
/// dropped.
pub fn spawn(pinned: Option<PathBuf>, source: Option<SourceKind>) -> Receiver<WatchEvent> {
    let (tx, rx) = channel();
    std::thread::Builder::new()
        .name("ctxviz-watch".into())
        .spawn(move || run(pinned, source, tx))
        .expect("spawning watch thread");
    rx
}

struct Watched {
    path: PathBuf,
    stamp: Option<WriteStamp>,
    root: Option<Option<String>>,
}

impl Watched {
    fn new(path: PathBuf) -> Watched {
        Watched { path, stamp: None, root: None }
    }

    /// Returns false when the receiver is gone.
    fn poll(&mut self, tx: &Sender<WatchEvent>) -> bool {
        let stamp = store::last_write(&self.path);
        if self.stamp.as_ref() == Some(&stamp) {
            return true;
        }
        match self.check(&self.path.clone()) {
            Ok(Some(snap)) => {
                self.stamp = Some(stamp);
                tx.send(WatchEvent::Snapshot(Box::new(snap))).is_ok()
            }
            Ok(None) => {
                self.stamp = Some(stamp);
                true
            }
            Err(e) => {
                // Leave the stamp unset so the next tick retries (e.g. mid-write).
                self.stamp = None;
                tx.send(WatchEvent::Error(format!("{e:#}"))).is_ok()
            }
        }
    }

    fn check(&mut self, path: &Path) -> anyhow::Result<Option<Snapshot>> {
        let st = SessionStore::open(path)?;
        let root = st.session().latest_root_id()?;
        if self.root.as_ref() == Some(&root) {
            return Ok(None);
        }
        let snap = Snapshot::load(&st, SnapshotOptions { tree: true, timeline: true })?;
        self.root = Some(root);
        Ok(snap)
    }
}

fn run(pinned: Option<PathBuf>, source: Option<SourceKind>, tx: Sender<WatchEvent>) {
    let follow = pinned.is_none();
    let first = match pinned {
        Some(p) => Ok(p),
        None => try_followed_store_for(source),
    };
    let mut cur = match first {
        Ok(p) => Some(Watched::new(p)),
        Err(e) => {
            if tx.send(WatchEvent::Error(e)).is_err() {
                return;
            }
            None
        }
    };
    let mut last_follow = Instant::now();
    loop {
        if follow && last_follow.elapsed() >= FOLLOW_POLL {
            last_follow = Instant::now();
            let recorded = CurrentSession::read().filter(|c| follows(c, source));
            if let Some(p) = recorded.and_then(|c| c.store).filter(|p| p.is_file()) {
                if cur.as_ref().map(|w| &w.path) != Some(&p) {
                    if tx.send(WatchEvent::Switched(p.clone())).is_err() {
                        return;
                    }
                    cur = Some(Watched::new(p));
                }
            }
        }
        if let Some(w) = cur.as_mut() {
            if !w.poll(&tx) {
                return;
            }
        }
        std::thread::sleep(POLL);
    }
}
