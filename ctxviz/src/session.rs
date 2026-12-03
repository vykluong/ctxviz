//! `<state dir>/current.json`: the session the status line last saw, so
//! `ctxviz open` and an unpinned TUI can follow it.
//!
//! `current.json` also records `cursor_dir`, the Cursor CLI config dir the
//! status line found the store in (it searches every candidate dir, so this
//! can differ from the dir the shell resolves), and `ctxviz_version`, the
//! binary that wrote it. It is written by rename without fsync.
//!
//! Also owns the state dir (`$CTXVIZ_STATE_DIR` or `<cursor dir>/ctxviz`, where
//! the cursor dir is resolved by [`crate::store::try_cursor_dir`], honoring
//! `$CTXVIZ_CURSOR_DIR` first; `<grok home>/ctxviz` on a Grok-only machine, see
//! [`resolve_state_dir`]), the hardened atomic writer every state file
//! goes through, and the sweep of stale temp files.
//!
//! The state dir depends on the environment (`$CTXVIZ_CURSOR_DIR`,
//! `$CURSOR_CONFIG_DIR`, and `$XDG_CONFIG_HOME` pick the Cursor dir), and the
//! status line, the shell, and a Kitty-launched `ctxviz open` do not always
//! share one. So `current.json` is read from every candidate state dir
//! ([`candidate_state_dirs`]), freshest first ([`freshest_current`]), and a
//! Grok session writes a second copy when one of those variables chose its
//! state dir ([`current_mirror_dir`]). `$CTXVIZ_STATE_DIR` turns both off.

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

/// Largest JSON state file ctxviz reads (`current.json`, `tui.json`, timeline
/// caches). Larger files read as missing.
pub const MAX_STATE_BYTES: u64 = 1024 * 1024;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CurrentSession {
    pub session_id: String,
    pub store: Option<PathBuf>,
    pub cwd: Option<PathBuf>,
    pub kitty_window_id: Option<String>,
    pub model: Option<String>,
    /// Unix seconds of the last write.
    pub ts: u64,
    /// The Cursor CLI config dir the store was found in. Absent in files
    /// written before this field existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor_dir: Option<PathBuf>,
    /// Version of the ctxviz binary that wrote the file. Absent in older files.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ctxviz_version: Option<String>,
    /// The agent CLI the session belongs to (`"grok"`); absent means Cursor,
    /// which is what every file written before this field existed holds.
    /// Never written for Cursor sessions, so their file is unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// The resolved Grok home, for Grok sessions. Absent otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grok_dir: Option<PathBuf>,
}

/// Overrides the state dir.
pub const CTXVIZ_STATE_DIR_ENV: &str = "CTXVIZ_STATE_DIR";

/// The one state dir: `$CTXVIZ_STATE_DIR` if set and non-empty, else
/// `ctxviz` in the Cursor CLI config dir ([`crate::store::try_cursor_dir`],
/// `~/.cursor/ctxviz` by default), except that a Grok-only machine (no
/// Cursor dir on disk and no Cursor variable set, a Grok home that is) uses
/// `<grok home>/ctxviz`. See
/// [`resolve_state_dir`]. Errors when neither is usable.
pub fn try_state_dir() -> Result<PathBuf> {
    resolve_state_dir(
        std::env::var_os(CTXVIZ_STATE_DIR_ENV),
        crate::store::try_cursor_dir_with_source(),
        || crate::source::grok::try_grok_dir().ok(),
        Path::is_dir,
    )
}

/// [`try_state_dir`] over explicit inputs, for tests.
///
/// 1. `state_env`, when set and non-empty.
/// 2. `<cursor dir>/ctxviz` when the Cursor dir exists on disk, or when a
///    Cursor variable chose it (`$CTXVIZ_CURSOR_DIR`, `$CURSOR_CONFIG_DIR`):
///    an explicit Cursor setting is honored as before. `$XDG_CONFIG_HOME` is
///    generic, not a Cursor setting, so `$XDG_CONFIG_HOME/cursor` counts only
///    when it exists.
/// 3. `<grok home>/ctxviz` when the Cursor dir is the `~/.cursor` default or
///    `$XDG_CONFIG_HOME/cursor`, it does not exist, and the Grok home
///    (`grok`, resolved lazily) exists.
/// 4. Otherwise `<cursor dir>/ctxviz` as before, and a Cursor dir that does
///    not resolve stays an error.
pub fn resolve_state_dir(
    state_env: Option<std::ffi::OsString>,
    cursor: Result<(PathBuf, crate::store::CursorDirSource)>,
    grok: impl FnOnce() -> Option<PathBuf>,
    is_dir: impl Fn(&Path) -> bool,
) -> Result<PathBuf> {
    if let Some(d) = state_env.filter(|d| !d.is_empty()) {
        return Ok(PathBuf::from(d));
    }
    let (cursor, source) = cursor?;
    let implicit = matches!(source, crate::store::CursorDirSource::Home | crate::store::CursorDirSource::XdgConfigHome);
    if implicit && !is_dir(&cursor) {
        if let Some(g) = grok().filter(|g| is_dir(g)) {
            return Ok(g.join("ctxviz"));
        }
    }
    Ok(cursor.join("ctxviz"))
}

/// Infallible [`try_state_dir`]: without a usable cursor dir (and no override) it
/// returns a path under [`crate::store::NO_HOME`], which reads as empty and
/// which [`write_atomic`] refuses to write.
pub fn state_dir() -> PathBuf {
    try_state_dir().unwrap_or_else(|_| PathBuf::from(crate::store::NO_HOME).join(".cursor/ctxviz"))
}

/// Every state dir that may hold the `current.json` to follow, the resolved
/// one ([`try_state_dir`]) first. See [`resolve_candidate_state_dirs`].
pub fn candidate_state_dirs() -> Vec<PathBuf> {
    resolve_candidate_state_dirs(
        std::env::var_os(CTXVIZ_STATE_DIR_ENV),
        try_state_dir().ok(),
        crate::store::candidate_cursor_dirs_from_env().into_iter().map(|(d, _)| d).collect(),
        crate::source::grok::try_grok_dir().ok(),
    )
}

/// [`candidate_state_dirs`] over explicit inputs, for tests.
///
/// `state_env` (`$CTXVIZ_STATE_DIR`), when set and non-empty, is the only
/// candidate: the override is absolute. Otherwise, in order and without
/// repeats: the resolved state dir, `ctxviz` in every candidate Cursor dir
/// ([`crate::store::candidate_cursor_dirs`]), and `<grok home>/ctxviz`. These
/// are all the dirs [`resolve_state_dir`] can pick for an environment that
/// differs from this one only in `$XDG_CONFIG_HOME` being unset, so a reader
/// that has the variable finds what a writer without it wrote. The other
/// direction (a writer whose `$XDG_CONFIG_HOME` the reader cannot see) is
/// covered by [`current_mirror_dir`]. Nothing is created or checked on disk.
pub fn resolve_candidate_state_dirs(
    state_env: Option<std::ffi::OsString>,
    resolved: Option<PathBuf>,
    cursor_dirs: Vec<PathBuf>,
    grok: Option<PathBuf>,
) -> Vec<PathBuf> {
    if let Some(d) = state_env.filter(|d| !d.is_empty()) {
        return vec![PathBuf::from(d)];
    }
    let all = resolved.into_iter().chain(cursor_dirs.into_iter().chain(grok).map(|d| d.join("ctxviz")));
    let mut out: Vec<PathBuf> = Vec::new();
    for dir in all {
        if !out.contains(&dir) {
            out.push(dir);
        }
    }
    out
}

/// A `ts` this far ahead of the clock still ranks as written now; one
/// further ahead ranks last in [`freshest_current`].
pub const CURRENT_TS_SKEW_SECS: u64 = 5;

/// The freshest valid `current.json` in `dirs`, with the dir it is in.
/// Every file goes through [`CurrentSession::read_from`] (size cap, parse,
/// id check); a dir without a valid one is skipped. Freshest is the highest
/// `ts`, and a tie goes to the earlier dir, so the resolved state dir wins
/// one. A `ts` more than [`CURRENT_TS_SKEW_SECS`] ahead of `now` (Unix
/// seconds) ranks below every other file instead of pinning a stale session
/// on top forever; it is still returned when it is the only valid file.
pub fn freshest_current(dirs: &[PathBuf], now: u64) -> Option<(PathBuf, CurrentSession)> {
    let rank = |c: &CurrentSession| if c.ts > now.saturating_add(CURRENT_TS_SKEW_SECS) { 0 } else { c.ts };
    let mut best: Option<(PathBuf, CurrentSession)> = None;
    for dir in dirs {
        let Some(cur) = CurrentSession::read_from(&dir.join("current.json")) else { continue };
        if best.as_ref().is_none_or(|(_, b)| rank(&cur) > rank(b)) {
            best = Some((dir.clone(), cur));
        }
    }
    best
}

/// Where the status line writes a second copy of a Grok session's
/// `current.json`, if anywhere. See [`resolve_current_mirror_dir`].
pub fn current_mirror_dir() -> Option<PathBuf> {
    resolve_current_mirror_dir(
        std::env::var_os(CTXVIZ_STATE_DIR_ENV),
        crate::store::try_cursor_dir_with_source(),
        crate::store::home,
        || crate::source::grok::try_grok_dir().ok(),
        Path::is_dir,
    )
}

/// [`current_mirror_dir`] over explicit inputs, for tests.
///
/// A reader that lacks the variable that chose the writer's Cursor dir cannot
/// know that dir: a `kitty.conf` background launch of `ctxviz open` sees
/// neither `$CTXVIZ_CURSOR_DIR` or `$CURSOR_CONFIG_DIR` exported in a shell
/// profile, nor `$XDG_CONFIG_HOME`. So when a variable chose the Cursor dir
/// the state dir is under, the mirror is the state dir an environment with
/// none of them resolves to: `~/.cursor/ctxviz` when `~/.cursor` exists, else
/// `<grok home>/ctxviz` when the Grok home exists. Both are among every
/// reader's candidates. `None` in every other case: with `$CTXVIZ_STATE_DIR`
/// set, when no variable chose the Cursor dir, when `$XDG_CONFIG_HOME/cursor`
/// does not exist (the state dir is then not under it), when neither base dir
/// exists (the mirror never creates `~/.cursor` or a Grok home), or when the
/// mirror would be the state dir itself.
pub fn resolve_current_mirror_dir(
    state_env: Option<std::ffi::OsString>,
    cursor: Result<(PathBuf, crate::store::CursorDirSource)>,
    home: impl FnOnce() -> Result<PathBuf>,
    grok: impl FnOnce() -> Option<PathBuf>,
    is_dir: impl Fn(&Path) -> bool,
) -> Option<PathBuf> {
    if state_env.is_some_and(|d| !d.is_empty()) {
        return None;
    }
    let (cursor, source) = cursor.ok()?;
    use crate::store::CursorDirSource;
    let from_variable = match source {
        CursorDirSource::CtxvizEnv | CursorDirSource::ConfigDirEnv => true,
        CursorDirSource::XdgConfigHome => is_dir(&cursor),
        CursorDirSource::Home => false,
    };
    if !from_variable {
        return None;
    }
    let home_cursor = home().ok().map(|h| h.join(".cursor")).filter(|d| is_dir(d));
    let base = home_cursor.or_else(|| grok().filter(|g| is_dir(g)))?;
    let dir = base.join("ctxviz");
    (dir != cursor.join("ctxviz")).then_some(dir)
}

/// Read at most [`MAX_STATE_BYTES`]; `None` when missing, unreadable, or larger.
pub fn read_capped(path: &Path) -> Option<Vec<u8>> {
    let f = std::fs::File::open(path).ok()?;
    let mut buf = Vec::new();
    f.take(MAX_STATE_BYTES + 1).read_to_end(&mut buf).ok()?;
    (buf.len() as u64 <= MAX_STATE_BYTES).then_some(buf)
}

/// Whether a file can be created in `dir` (created first, mode 0o700, like
/// [`write_atomic_with`] does): a probe file is created and removed. False
/// under [`crate::store::NO_HOME`].
pub fn dir_writable(dir: &Path) -> bool {
    if dir.starts_with(crate::store::NO_HOME)
        || std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir).is_err()
    {
        return false;
    }
    let nanos = SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.subsec_nanos());
    let probe = dir.join(format!(".probe.tmp.{}.{nanos}", std::process::id()));
    let ok = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&probe).is_ok();
    if ok {
        let _ = std::fs::remove_file(&probe);
    }
    ok
}

pub fn current_path() -> PathBuf {
    state_dir().join("current.json")
}

/// `<state dir>/tui.json`: TUI layout remembered across runs.
pub fn tui_state_path() -> PathBuf {
    state_dir().join("tui.json")
}

/// Contents of `tui.json`. Every field is optional (`#[serde(default)]`) and
/// unknown fields are ignored, so fields can be added without breaking old files.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TuiState {
    /// Explorer width in columns, set with `[`/`]`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub explorer_cols: Option<u16>,
}

impl TuiState {
    /// Missing or corrupt files read as `None`.
    pub fn read_from(path: &Path) -> Option<TuiState> {
        serde_json::from_slice(&read_capped(path)?).ok()
    }

    pub fn write_to(&self, path: &Path) -> Result<()> {
        write_atomic(path, &serde_json::to_vec_pretty(self)?)
    }
}

/// Whether [`write_atomic_with`] flushes the temp file to disk before the rename.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Durability {
    /// `sync_all` before the rename: the new contents survive a crash.
    Sync,
    /// Rename only. Readers still see the old or the new file, never a torn
    /// one, but a crash can lose the latest write. Fine for a cache that is
    /// rewritten on every status line tick.
    NoSync,
}

/// [`write_atomic_with`] with [`Durability::Sync`].
pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    write_atomic_with(path, bytes, Durability::Sync)
}

/// Write `bytes` to `path` atomically: a fresh temp file in the same dir
/// (`create_new`, mode 0o600, unique name `.<name>.tmp.<pid>.<nanos>.<n>`),
/// `sync_all` when `durability` is [`Durability::Sync`], then rename. Missing
/// parent dirs are created with mode 0o700. An existing parent dir owned by
/// us with looser bits is tightened to 0o700, and the renamed file to 0o600
/// (symlinks are never chmodded). Paths under [`crate::store::NO_HOME`] are
/// refused. A process killed before the rename leaves its temp file behind;
/// [`sweep_stale_tmp_files`] removes those.
pub fn write_atomic_with(path: &Path, bytes: &[u8], durability: Durability) -> Result<()> {
    if path.starts_with(crate::store::NO_HOME) {
        // The sentinel path is internal; do not show it to the user.
        bail!("not writing state: HOME is not set (or CURSOR_CONFIG_DIR or XDG_CONFIG_HOME is not absolute) and CTXVIZ_STATE_DIR is empty; set CTXVIZ_CURSOR_DIR to the Cursor CLI config dir");
    }
    let name = path.file_name().with_context(|| format!("no file name in {}", path.display()))?;
    let dir = match path.parent() {
        Some(d) if !d.as_os_str().is_empty() => d,
        _ => Path::new("."),
    };
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .with_context(|| format!("creating {}", dir.display()))?;
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.subsec_nanos());
    let mut tmp_name = std::ffi::OsString::from(".");
    tmp_name.push(name);
    tmp_name.push(format!(".tmp.{}.{nanos}.{}", std::process::id(), COUNTER.fetch_add(1, Ordering::Relaxed)));
    let tmp = dir.join(tmp_name);
    let result = (|| -> Result<()> {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)
            .with_context(|| format!("creating {}", tmp.display()))?;
        f.write_all(bytes).with_context(|| format!("writing {}", tmp.display()))?;
        if durability == Durability::Sync {
            f.sync_all().with_context(|| format!("syncing {}", tmp.display()))?;
        }
        #[cfg(unix)]
        {
            // The temp file was just created by us, so its owner is our uid.
            use std::os::unix::fs::MetadataExt;
            let uid = f.metadata().with_context(|| format!("stat {}", tmp.display()))?.uid();
            tighten(dir, |m| m.is_dir() && m.uid() == uid, 0o700)
                .with_context(|| format!("tightening {}", dir.display()))?;
        }
        std::fs::rename(&tmp, path).with_context(|| format!("renaming to {}", path.display()))?;
        #[cfg(unix)]
        tighten(path, |m| m.is_file(), 0o600).with_context(|| format!("tightening {}", path.display()))?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// Set `path` to `mode` when its permission bits are looser than `mode` and
/// `accept` approves its `symlink_metadata` (a symlink is never accepted, so
/// nothing is chmodded through one). A missing path is left alone.
#[cfg(unix)]
pub(crate) fn tighten(path: &Path, accept: impl Fn(&std::fs::Metadata) -> bool, mode: u32) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    if meta.file_type().is_symlink() || !accept(&meta) || meta.permissions().mode() & 0o777 & !mode == 0 {
        return Ok(());
    }
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
}

impl CurrentSession {
    /// The session to follow: the freshest valid `current.json` of the
    /// candidate state dirs ([`CurrentSession::read_located`]).
    pub fn read() -> Option<CurrentSession> {
        Self::read_located().map(|(_, cur)| cur)
    }

    /// [`CurrentSession::read`] with the state dir the file was found in
    /// ([`freshest_current`] over [`candidate_state_dirs`]).
    pub fn read_located() -> Option<(PathBuf, CurrentSession)> {
        freshest_current(&candidate_state_dirs(), Self::now_ts())
    }

    /// `None` when missing, over [`MAX_STATE_BYTES`], unparsable, or holding
    /// a `session_id` that is not [`crate::text::valid_id`].
    pub fn read_from(path: &Path) -> Option<CurrentSession> {
        let cur: CurrentSession = serde_json::from_slice(&read_capped(path)?).ok()?;
        crate::text::valid_id(&cur.session_id).then_some(cur)
    }

    /// Write to the resolved state dir. A Grok session is also written to
    /// [`current_mirror_dir`], best effort, when there is one; a Cursor
    /// session is written once, as before.
    pub fn write(&self) -> Result<()> {
        self.write_to(&current_path())?;
        if self.source_kind() == Some(crate::source::SourceKind::Grok) {
            if let Some(dir) = current_mirror_dir() {
                let _ = self.write_to(&dir.join("current.json"));
            }
        }
        Ok(())
    }

    /// Refuses a `session_id` that is not [`crate::text::valid_id`]. Written
    /// with [`Durability::NoSync`]: the status line rewrites this file on every
    /// tick, the rename alone keeps readers from seeing a torn file, and the
    /// fsync was slow enough that the host killed the status line mid-write.
    pub fn write_to(&self, path: &Path) -> Result<()> {
        if !crate::text::valid_id(&self.session_id) {
            bail!("invalid session id {:?}", self.session_id);
        }
        write_atomic_with(path, &serde_json::to_vec_pretty(self)?, Durability::NoSync)
    }

    /// The session's source: Cursor when `source` is absent, `None` for a
    /// value this binary does not know (written by a newer one).
    pub fn source_kind(&self) -> Option<crate::source::SourceKind> {
        use crate::source::SourceKind;
        match self.source.as_deref() {
            None => Some(SourceKind::Cursor),
            Some(s) => [SourceKind::Cursor, SourceKind::Grok].into_iter().find(|k| k.as_str() == s),
        }
    }

    pub fn now_ts() -> u64 {
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
    }
}

/// Temp files [`write_atomic_with`] left behind are removed after this long.
pub const TMP_STALE_AFTER: Duration = Duration::from_secs(60 * 60);

/// Delete regular files in `dir` whose name `keep_name` accepts and that were
/// last modified more than `max_age` ago. Uses `symlink_metadata`, so a
/// symlink is never followed or removed. Best effort; returns how many were
/// removed (0 when `dir` is missing).
pub fn sweep_dir(dir: &Path, max_age: Duration, keep_name: impl Fn(&str) -> bool) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else { return 0 };
    let now = SystemTime::now();
    let mut removed = 0;
    for e in entries.flatten() {
        if !keep_name(&e.file_name().to_string_lossy()) {
            continue;
        }
        let Ok(meta) = std::fs::symlink_metadata(e.path()) else { continue };
        let old = meta.modified().ok().and_then(|m| now.duration_since(m).ok()).is_some_and(|age| age > max_age);
        if meta.is_file() && old && std::fs::remove_file(e.path()).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// Whether `name` looks like a [`write_atomic_with`] temp file.
pub fn is_tmp_name(name: &str) -> bool {
    name.starts_with('.') && name.contains(".tmp.")
}

/// Remove [`write_atomic_with`] temp files older than [`TMP_STALE_AFTER`] from
/// `dir`. Returns how many were removed.
pub fn sweep_tmp_files_in(dir: &Path) -> usize {
    sweep_dir(dir, TMP_STALE_AFTER, is_tmp_name)
}

/// [`sweep_tmp_files_in`] on the state dir, run on TUI start. Does not create
/// the state dir; 0 when it cannot be resolved.
pub fn sweep_stale_tmp_files() -> usize {
    try_state_dir().map_or(0, |d| sweep_tmp_files_in(&d))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn mode(p: &Path) -> u32 {
        std::fs::symlink_metadata(p).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn write_atomic_tightens_existing_loose_dir() {
        let root = crate::test_support::TempDir::new("session-loose-dir");
        let state = root.join("state");
        std::fs::create_dir(&state).unwrap();
        std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o755)).unwrap();
        write_atomic(&state.join("current.json"), b"{}").unwrap();
        assert_eq!(mode(&state), 0o700);
        assert_eq!(mode(&state.join("current.json")), 0o600);
    }

    #[test]
    fn write_atomic_tightens_existing_loose_file() {
        let root = crate::test_support::TempDir::new("session-loose-file");
        let path = root.join("tui.json");
        std::fs::write(&path, "{}").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        TuiState { explorer_cols: Some(30) }.write_to(&path).unwrap();
        assert_eq!(mode(&path), 0o600);
        assert_eq!(TuiState::read_from(&path), Some(TuiState { explorer_cols: Some(30) }));
    }

    #[test]
    fn write_atomic_leaves_private_dir_at_0700() {
        let root = crate::test_support::TempDir::new("session-strict-dir");
        let state = root.join("state");
        std::fs::create_dir(&state).unwrap();
        std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o700)).unwrap();
        write_atomic(&state.join("x.json"), b"{}").unwrap();
        assert_eq!(mode(&state), 0o700);
    }

    #[test]
    fn tighten_never_chmods_through_symlink() {
        let root = crate::test_support::TempDir::new("session-tighten-link");
        let target = root.join("victim");
        std::fs::write(&target, "keep").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644)).unwrap();
        let link = root.join("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        tighten(&link, |_| true, 0o600).unwrap();
        assert_eq!(mode(&target), 0o644);
        tighten(&root.join("missing"), |_| true, 0o600).unwrap();
    }

    #[test]
    fn no_home_write_error_hides_placeholder_path() {
        let path = PathBuf::from(crate::store::NO_HOME).join(".cursor/ctxviz/current.json");
        let err = format!("{:#}", write_atomic(&path, b"{}").unwrap_err());
        assert!(err.contains("HOME is not set"), "{err}");
        assert!(err.contains("CTXVIZ_CURSOR_DIR"), "{err}");
        assert!(!err.contains(crate::store::NO_HOME), "{err}");
    }

    #[test]
    fn current_session_parses_old_files() {
        let old = br#"{"session_id":"abc","store":"/s/store.db","cwd":"/w","kitty_window_id":"3","model":"m","ts":7}"#;
        let root = crate::test_support::TempDir::new("session-old-current");
        let path = root.join("current.json");
        std::fs::write(&path, old).unwrap();
        let cur = CurrentSession::read_from(&path).unwrap();
        assert_eq!((cur.session_id.as_str(), cur.ts), ("abc", 7));
        assert_eq!((cur.cursor_dir.as_deref(), cur.ctxviz_version.as_deref()), (None, None));
        // Absent fields stay absent on write; present ones round-trip.
        let json = String::from_utf8(serde_json::to_vec(&cur).unwrap()).unwrap();
        assert!(!json.contains("cursor_dir") && !json.contains("ctxviz_version"), "{json}");
        let new = CurrentSession { cursor_dir: Some("/c".into()), ctxviz_version: Some("1.2.3".into()), ..cur };
        new.write_to(&path).unwrap();
        assert_eq!(CurrentSession::read_from(&path), Some(new));
    }

    #[test]
    fn current_session_source_fields_round_trip() {
        use crate::source::SourceKind;
        let root = crate::test_support::TempDir::new("session-source-fields");
        let path = root.join("current.json");
        let cursor = CurrentSession { session_id: "abc".into(), ts: 7, ..Default::default() };
        cursor.write_to(&path).unwrap();
        let json = std::fs::read_to_string(&path).unwrap();
        assert!(!json.contains("source") && !json.contains("grok_dir"), "{json}");
        let back = CurrentSession::read_from(&path).unwrap();
        assert_eq!((back.source_kind(), &back), (Some(SourceKind::Cursor), &cursor));

        let grok = CurrentSession { source: Some("grok".into()), grok_dir: Some("/g/.grok".into()), ..cursor };
        grok.write_to(&path).unwrap();
        let json = std::fs::read_to_string(&path).unwrap();
        assert!(json.contains(r#""source": "grok""#) && json.contains(r#""grok_dir": "/g/.grok""#), "{json}");
        let back = CurrentSession::read_from(&path).unwrap();
        assert_eq!((back.source_kind(), &back), (Some(SourceKind::Grok), &grok));

        // The previous struct (no new fields) still reads the new file.
        #[derive(Deserialize)]
        #[allow(dead_code)]
        struct Old {
            session_id: String,
            store: Option<PathBuf>,
            cwd: Option<PathBuf>,
            kitty_window_id: Option<String>,
            model: Option<String>,
            ts: u64,
            #[serde(default)]
            cursor_dir: Option<PathBuf>,
            #[serde(default)]
            ctxviz_version: Option<String>,
        }
        let old: Old = serde_json::from_str(&json).unwrap();
        assert_eq!((old.session_id.as_str(), old.ts), ("abc", 7));
        // An unknown source from a newer binary reads as unknown, not Cursor.
        assert_eq!(CurrentSession { source: Some("other".into()), ..grok }.source_kind(), None);
    }

    #[test]
    fn sweep_dir_keeps_fresh_and_skips_symlinks() {
        let root = crate::test_support::TempDir::new("session-sweep");
        let past = SystemTime::now() - Duration::from_secs(2 * 60 * 60);
        let set_old = |p: &Path| std::fs::File::options().write(true).open(p).unwrap().set_modified(past).unwrap();
        let stale = root.join(".current.json.tmp.1.2.0");
        let fresh = root.join(".current.json.tmp.1.3.1");
        let other = root.join("current.json");
        for p in [&stale, &fresh, &other] {
            std::fs::write(p, "{}").unwrap();
        }
        set_old(&stale);
        set_old(&other);
        // A fresh symlink to an old file is not removed: its own mtime counts,
        // and a symlink is never a regular file.
        let target = root.join(".victim.tmp.0");
        std::fs::write(&target, "keep").unwrap();
        let link = root.join(".link.tmp.0");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        set_old(&target);
        let sub = root.join(".dir.tmp.0");
        std::fs::create_dir(&sub).unwrap();

        assert_eq!(sweep_dir(&root, TMP_STALE_AFTER, |n| n.starts_with(".current") || n.starts_with(".link")), 1);
        assert!(!stale.exists());
        assert!(fresh.exists());
        assert!(other.exists());
        assert!(std::fs::symlink_metadata(&link).is_ok());
        assert!(target.exists());
        assert_eq!(sweep_tmp_files_in(&root), 1, "the old target itself matches");
        assert!(sub.is_dir());
        assert_eq!(sweep_dir(&root.join("missing"), TMP_STALE_AFTER, |_| true), 0);
        assert!(!is_tmp_name("current.json") && !is_tmp_name(".hidden") && is_tmp_name(".tui.json.tmp.9.9.9"));
    }

    /// A temp root with optional `cursor` and `grok` dirs on disk.
    fn state_matrix_root(name: &str, cursor: bool, grok: bool) -> crate::test_support::TempDir {
        let root = crate::test_support::TempDir::new(name);
        for (make, sub) in [(cursor, "home/.cursor"), (grok, "home/.grok")] {
            if make {
                std::fs::create_dir_all(root.join(sub)).unwrap();
            }
        }
        root
    }

    fn resolve_in(root: &Path, state_env: Option<&Path>) -> Result<PathBuf> {
        let cursor = Ok((root.join("home/.cursor"), crate::store::CursorDirSource::Home));
        let grok = root.join("home/.grok");
        resolve_state_dir(state_env.map(|p| p.as_os_str().to_owned()), cursor, || Some(grok), Path::is_dir)
    }

    #[test]
    fn state_dir_matrix() {
        // (cursor dir on disk, grok home on disk, expected dir under the temp root)
        for (cursor, grok, want) in [
            (true, false, "home/.cursor/ctxviz"),
            (false, true, "home/.grok/ctxviz"),
            (true, true, "home/.cursor/ctxviz"),
            (false, false, "home/.cursor/ctxviz"),
        ] {
            let root = state_matrix_root("session-state-matrix", cursor, grok);
            assert_eq!(resolve_in(&root, None).unwrap(), root.join(want), "cursor={cursor} grok={grok}");
            // An empty override counts as unset.
            assert_eq!(resolve_in(&root, Some(Path::new(""))).unwrap(), root.join(want));
            // CTXVIZ_STATE_DIR wins in every case.
            let state = root.join("state");
            assert_eq!(resolve_in(&root, Some(&state)).unwrap(), state);
            // Resolving never creates anything.
            assert!(!root.join(want).exists() && !state.exists());
        }
    }

    #[test]
    fn state_dir_grok_fallback_edges() {
        use crate::store::CursorDirSource;
        let root = state_matrix_root("session-state-edges", false, true);
        let grok = root.join("home/.grok");
        // An explicit Cursor dir is honored even when missing.
        for source in [CursorDirSource::CtxvizEnv, CursorDirSource::ConfigDirEnv] {
            let cfg = root.join("cfg");
            let got = resolve_state_dir(None, Ok((cfg.clone(), source)), || Some(grok.clone()), Path::is_dir);
            assert_eq!(got.unwrap(), cfg.join("ctxviz"), "{source}");
        }
        // $XDG_CONFIG_HOME/cursor is not a Cursor setting: missing, the Grok
        // home wins; present (an existing Cursor user), it is kept.
        let xdg = root.join("xdg/cursor");
        let got = resolve_state_dir(
            None,
            Ok((xdg.clone(), CursorDirSource::XdgConfigHome)),
            || Some(grok.clone()),
            Path::is_dir,
        );
        assert_eq!(got.unwrap(), grok.join("ctxviz"));
        std::fs::create_dir_all(&xdg).unwrap();
        let got = resolve_state_dir(
            None,
            Ok((xdg.clone(), CursorDirSource::XdgConfigHome)),
            || Some(grok.clone()),
            Path::is_dir,
        );
        assert_eq!(got.unwrap(), xdg.join("ctxviz"));
        // Missing, with no Grok home either: the Cursor path as before.
        let none = root.join("none/cursor");
        let got = resolve_state_dir(None, Ok((none.clone(), CursorDirSource::XdgConfigHome)), || None, Path::is_dir);
        assert_eq!(got.unwrap(), none.join("ctxviz"));
        // An unresolvable Cursor dir stays an error, Grok home or not.
        let got = resolve_state_dir(None, Err(anyhow::anyhow!("HOME is not set")), || Some(grok.clone()), Path::is_dir);
        assert!(format!("{:#}", got.unwrap_err()).contains("HOME is not set"));
        // An unresolvable Grok home falls back to the Cursor default.
        let cursor = root.join("home/.cursor");
        let got = resolve_state_dir(None, Ok((cursor.clone(), CursorDirSource::Home)), || None, Path::is_dir);
        assert_eq!(got.unwrap(), cursor.join("ctxviz"));
        // The Grok home is only resolved when it can matter.
        let existing = state_matrix_root("session-state-lazy", true, false);
        let c = existing.join("home/.cursor");
        let got = resolve_state_dir(None, Ok((c.clone(), CursorDirSource::Home)), || panic!("resolved"), Path::is_dir);
        assert_eq!(got.unwrap(), c.join("ctxviz"));
    }

    fn cur(id: &str, ts: u64) -> CurrentSession {
        CurrentSession { session_id: id.into(), ts, ..Default::default() }
    }

    #[test]
    fn candidate_state_dirs_order_dedup_and_override() {
        let p = PathBuf::from;
        let cursors = || vec![p("/xdg/cursor"), p("/home/u/.cursor")];
        // Resolved first, then each Cursor candidate, then the Grok home.
        let got =
            resolve_candidate_state_dirs(None, Some(p("/xdg/cursor/ctxviz")), cursors(), Some(p("/home/u/.grok")));
        assert_eq!(got, vec![p("/xdg/cursor/ctxviz"), p("/home/u/.cursor/ctxviz"), p("/home/u/.grok/ctxviz")]);
        // A Grok-only resolution leads, and is not repeated.
        let got =
            resolve_candidate_state_dirs(None, Some(p("/home/u/.grok/ctxviz")), cursors(), Some(p("/home/u/.grok")));
        assert_eq!(got, vec![p("/home/u/.grok/ctxviz"), p("/xdg/cursor/ctxviz"), p("/home/u/.cursor/ctxviz")]);
        // Nothing resolves: no candidates.
        assert!(resolve_candidate_state_dirs(None, None, vec![], None).is_empty());
        // CTXVIZ_STATE_DIR is the only candidate; an empty value is unset.
        let got = resolve_candidate_state_dirs(Some("/state".into()), Some(p("/a")), cursors(), Some(p("/g")));
        assert_eq!(got, vec![p("/state")]);
        let got = resolve_candidate_state_dirs(Some("".into()), Some(p("/a")), vec![], None);
        assert_eq!(got, vec![p("/a")]);
    }

    #[test]
    fn freshest_current_takes_the_newest_valid_file() {
        let root = crate::test_support::TempDir::new("session-freshest");
        let dirs: Vec<PathBuf> = ["a", "b", "c", "d"].iter().map(|d| root.join(d)).collect();
        let now = 1_000_000;
        assert_eq!(freshest_current(&dirs, now), None);
        cur("old", now - 50).write_to(&dirs[0].join("current.json")).unwrap();
        cur("new", now - 10).write_to(&dirs[1].join("current.json")).unwrap();
        let got = freshest_current(&dirs, now).unwrap();
        assert_eq!((got.0.as_path(), got.1.session_id.as_str()), (dirs[1].as_path(), "new"));
        // A tie goes to the earlier dir.
        cur("tie", now - 10).write_to(&dirs[2].join("current.json")).unwrap();
        assert_eq!(freshest_current(&dirs, now).unwrap().1.session_id, "new");
        // An invalid id, an unparsable file, and an oversized file are skipped
        // however new they claim to be.
        std::fs::create_dir_all(&dirs[3]).unwrap();
        let bad = dirs[3].join("current.json");
        std::fs::write(
            &bad,
            format!(
                r#"{{"session_id":"../x","store":null,"cwd":null,"kitty_window_id":null,"model":null,"ts":{now}}}"#
            ),
        )
        .unwrap();
        assert_eq!(freshest_current(&dirs, now).unwrap().1.session_id, "new");
        std::fs::write(&bad, "{").unwrap();
        assert_eq!(freshest_current(&dirs, now).unwrap().1.session_id, "new");
        std::fs::write(&bad, vec![b' '; MAX_STATE_BYTES as usize + 1]).unwrap();
        assert_eq!(freshest_current(&dirs, now).unwrap().1.session_id, "new");
        // Slight clock skew is fine; a far-future stamp ranks last, but is
        // still used when nothing else is valid.
        cur("skew", now + CURRENT_TS_SKEW_SECS).write_to(&bad).unwrap();
        assert_eq!(freshest_current(&dirs, now).unwrap().1.session_id, "skew");
        cur("future", now + 3600).write_to(&bad).unwrap();
        assert_eq!(freshest_current(&dirs, now).unwrap().1.session_id, "new");
        assert_eq!(freshest_current(&dirs[3..], now).unwrap().1.session_id, "future");
    }

    #[test]
    fn current_mirror_dir_only_for_a_variable_chosen_state_dir() {
        use crate::store::CursorDirSource;
        let root = crate::test_support::TempDir::new("session-mirror");
        let (xdg, home, grok) = (root.join("xdg/cursor"), root.join("home"), root.join("home/.grok"));
        let mirror = |state: Option<&str>, cursor: &Path, source| {
            resolve_current_mirror_dir(
                state.map(Into::into),
                Ok((cursor.to_path_buf(), source)),
                || Ok(home.clone()),
                || Some(grok.clone()),
                Path::is_dir,
            )
        };
        let x = CursorDirSource::XdgConfigHome;
        // No XDG Cursor dir on disk: the state dir is not under it, no mirror.
        std::fs::create_dir_all(&grok).unwrap();
        assert_eq!(mirror(None, &xdg, x), None);
        // State under $XDG_CONFIG_HOME/cursor: mirror to the Grok home, or to
        // ~/.cursor once that exists (what a reader without XDG resolves).
        std::fs::create_dir_all(&xdg).unwrap();
        assert_eq!(mirror(None, &xdg, x), Some(grok.join("ctxviz")));
        std::fs::create_dir_all(home.join(".cursor")).unwrap();
        assert_eq!(mirror(None, &xdg, x), Some(home.join(".cursor/ctxviz")));
        // Never with CTXVIZ_STATE_DIR, nor for the ~/.cursor default.
        assert_eq!(mirror(Some("/state"), &xdg, x), None);
        assert_eq!(mirror(Some(""), &xdg, x), Some(home.join(".cursor/ctxviz")));
        assert_eq!(mirror(None, &xdg, CursorDirSource::Home), None);
        // A dir chosen by a Cursor variable is mirrored too, existing or not:
        // a reader started by Kitty does not see a shell profile's exports.
        let cli = root.join("cursor-cli/.cursor");
        for source in [CursorDirSource::CtxvizEnv, CursorDirSource::ConfigDirEnv] {
            assert_eq!(mirror(None, &cli, source), Some(home.join(".cursor/ctxviz")), "{source}");
            assert_eq!(mirror(Some("/state"), &cli, source), None, "{source}");
            // The variable pointing at ~/.cursor itself: nothing to mirror.
            assert_eq!(mirror(None, &home.join(".cursor"), source), None, "{source}");
        }
        // XDG_CONFIG_HOME pointing at the home itself: nothing to mirror.
        assert_eq!(mirror(None, &home.join(".cursor"), x), None);
        // Neither base dir exists: nothing is created for a mirror.
        let bare = root.join("bare");
        let got = resolve_current_mirror_dir(None, Ok((xdg.clone(), x)), || Ok(bare.clone()), || None, Path::is_dir);
        assert_eq!(got, None);
        let got = resolve_current_mirror_dir(None, Err(anyhow::anyhow!("no home")), || Ok(bare), || None, Path::is_dir);
        assert_eq!(got, None);
    }
}
