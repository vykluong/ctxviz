//! The unpinned TUI's session choice (`tui` without `--chat`, `--cwd`, or
//! `--latest`) under a source filter, in process with a temp `HOME` and every
//! dir variable pointed into it, so the real `~/.cursor` and `~/.grok` are
//! never read or written. All sessions are synthetic.

mod common;

use common::TempDir;
use common::{
    grok_meta, synthetic, synthetic_grok, write_grok_meta, write_synthetic_grok_session, write_synthetic_store,
};
use ctxviz::session::CurrentSession;
use ctxviz::source::SourceKind;
use ctxviz::tui::watch::{followed_store, try_followed_store, try_followed_store_for};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, SystemTime};

static ENV_LOCK: Mutex<()> = Mutex::new(());

fn env_lock() -> MutexGuard<'static, ()> {
    ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// Restores an env var on drop.
struct EnvVar(&'static str, Option<std::ffi::OsString>);

impl EnvVar {
    fn set(key: &'static str, val: Option<&std::ffi::OsStr>) -> EnvVar {
        let old = std::env::var_os(key);
        match val {
            Some(v) => std::env::set_var(key, v),
            None => std::env::remove_var(key),
        }
        EnvVar(key, old)
    }
}

impl Drop for EnvVar {
    fn drop(&mut self) {
        match &self.1 {
            Some(v) => std::env::set_var(self.0, v),
            None => std::env::remove_var(self.0),
        }
    }
}

/// A temp home with one Grok session and one Cursor chat, both of the
/// workspace `home`, the Cursor chat written more recently.
struct Home {
    _root: TempDir,
    home: PathBuf,
    state: PathBuf,
    grok: PathBuf,
    cursor: PathBuf,
    _env: Vec<EnvVar>,
}

impl Home {
    fn new(name: &str) -> Home {
        let root = TempDir::new(name);
        let home = root.join("home");
        let state = root.join("state");
        std::fs::create_dir_all(&home).unwrap();
        let env = vec![
            EnvVar::set("HOME", Some(home.as_os_str())),
            EnvVar::set("CTXVIZ_STATE_DIR", Some(state.as_os_str())),
            EnvVar::set("CTXVIZ_CURSOR_DIR", Some(home.join(".cursor").as_os_str())),
            EnvVar::set("CTXVIZ_GROK_DIR", Some(home.join(".grok").as_os_str())),
            EnvVar::set("CURSOR_CONFIG_DIR", None),
            EnvVar::set("XDG_CONFIG_HOME", None),
            EnvVar::set("GROK_HOME", None),
            EnvVar::set("CTXVIZ_SOURCE", None),
            EnvVar::set("CTXVIZ_NO_GIT", Some("1".as_ref())),
        ];
        let grok = write_synthetic_grok_session(&home.join(".grok"));
        write_grok_meta(&grok, &grok_meta(synthetic_grok::SESSION_ID, &home, None));
        let dir = home.join(".cursor/chats").join(ctxviz::store::project_hash(&home)).join(synthetic::AGENT_ID);
        std::fs::create_dir_all(&dir).unwrap();
        let cursor = dir.join("store.db");
        write_synthetic_store(&cursor);
        age(&grok, 600);
        age(&cursor, 10);
        Home { _root: root, home, state, grok, cursor, _env: env }
    }

    /// Record the Cursor chat in `current.json`, with `cwd` as its workspace.
    fn record_cursor(&self, cwd: Option<&Path>) {
        let cur = CurrentSession {
            session_id: synthetic::AGENT_ID.into(),
            store: Some(self.cursor.clone()),
            cwd: cwd.map(Path::to_path_buf),
            ts: 1,
            ..Default::default()
        };
        cur.write_to(&self.state.join("current.json")).unwrap();
    }
}

/// Set the mtime of `db` (and its WAL, when present) to `secs_ago` seconds ago.
fn age(db: &Path, secs_ago: u64) {
    let t = SystemTime::now() - Duration::from_secs(secs_ago);
    for p in [db.to_path_buf(), PathBuf::from(format!("{}-wal", db.display()))] {
        if let Ok(f) = std::fs::File::options().write(true).open(&p) {
            f.set_modified(t).unwrap();
        }
    }
}

#[test]
fn source_filter_narrows_the_fallback_session() {
    let _g = env_lock();
    let h = Home::new("tui-follow-fallback");
    // No current.json: the newest session of any workspace, of the source.
    assert_eq!(try_followed_store_for(None), Ok(h.cursor.clone()));
    assert_eq!(try_followed_store_for(Some(SourceKind::Grok)), Ok(h.grok.clone()));
    assert_eq!(try_followed_store_for(Some(SourceKind::Cursor)), Ok(h.cursor.clone()));
    let _src = EnvVar::set("CTXVIZ_SOURCE", Some("grok".as_ref()));
    assert_eq!(followed_store(), Some(h.grok.clone()));
}

#[test]
fn source_filter_skips_a_recorded_session_of_another_source() {
    let _g = env_lock();
    let h = Home::new("tui-follow-recorded");
    h.record_cursor(Some(&h.home));
    assert_eq!(try_followed_store_for(None), Ok(h.cursor.clone()));
    assert_eq!(try_followed_store_for(Some(SourceKind::Cursor)), Ok(h.cursor.clone()));
    // A Cursor session recorded: a Grok follower takes the newest Grok session
    // of the recorded workspace.
    assert_eq!(try_followed_store_for(Some(SourceKind::Grok)), Ok(h.grok.clone()));
    h.record_cursor(None);
    let err = try_followed_store_for(Some(SourceKind::Grok)).unwrap_err();
    assert!(err.contains("is not a grok session, and current.json records no workspace"), "{err}");
}

#[test]
fn invalid_ctxviz_source_is_an_error() {
    let _g = env_lock();
    let h = Home::new("tui-follow-invalid");
    let _src = EnvVar::set("CTXVIZ_SOURCE", Some("claude".as_ref()));
    let err = try_followed_store().unwrap_err();
    assert!(err.contains("CTXVIZ_SOURCE") && err.contains("claude"), "{err}");
    assert_eq!(followed_store(), None);

    // `ctxviz tui` refuses it before it takes over the terminal, pinned or not.
    for args in [&["tui"][..], &["tui", "--latest"]] {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_ctxviz"))
            .args(args)
            .current_dir(&h.home)
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{args:?}: {stderr}");
        assert!(stderr.contains("CTXVIZ_SOURCE") && stderr.contains("claude"), "{args:?}: {stderr}");
    }
}
