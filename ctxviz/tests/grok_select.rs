//! Store selection across sources (`--chat`, `--latest`, `--source`, the
//! default) and the Grok status line breakdown, through the binary with a
//! temp `HOME` and every dir variable removed, so the real `~/.cursor` and
//! `~/.grok` are never read or written. All sessions are synthetic.

mod common;

use common::{
    grok_meta, synthetic, synthetic_grok, write_grok_meta, write_synthetic_grok_session, write_synthetic_store, TempDir,
};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, SystemTime};

const BIN: &str = env!("CARGO_BIN_EXE_ctxviz");

const DIR_VARS: [&str; 9] = [
    "CTXVIZ_CURSOR_DIR",
    "CURSOR_CONFIG_DIR",
    "XDG_CONFIG_HOME",
    "CTXVIZ_STATE_DIR",
    "CTXVIZ_GROK_DIR",
    "GROK_HOME",
    "CTXVIZ_SOURCE",
    "KITTY_LISTEN_ON",
    "KITTY_WINDOW_ID",
];

/// A temp `HOME` with an optional Grok session in `~/.grok` (its `meta.json`
/// names `HOME` as the workspace, without `updatedAtMs`) and an optional
/// Cursor chat in `~/.cursor/chats/<md5(home)>/<agent id>/store.db`. Commands
/// run with `HOME` as the cwd, so both belong to the default workspace.
struct Home {
    _root: TempDir,
    home: PathBuf,
    state: PathBuf,
}

impl Home {
    fn new(name: &str, grok: bool, cursor: bool) -> (Home, Option<PathBuf>, Option<PathBuf>) {
        let root = TempDir::new(name);
        let home = root.join("home");
        let state = root.join("state");
        std::fs::create_dir_all(&home).unwrap();
        let g = grok.then(|| {
            let db = write_synthetic_grok_session(&home.join(".grok"));
            write_grok_meta(&db, &grok_meta(GROK, &home, None));
            db
        });
        let c = cursor.then(|| {
            let dir = home.join(".cursor/chats").join(ctxviz::store::project_hash(&home)).join(synthetic::AGENT_ID);
            std::fs::create_dir_all(&dir).unwrap();
            let p = dir.join("store.db");
            write_synthetic_store(&p);
            p
        });
        (Home { _root: root, home, state }, g, c)
    }

    fn cmd(&self, args: &[&str], env: &[(&str, &str)]) -> Command {
        let mut cmd = Command::new(BIN);
        cmd.args(args).env("HOME", &self.home).current_dir(&self.home);
        for k in DIR_VARS {
            cmd.env_remove(k);
        }
        cmd.env("CTXVIZ_STATE_DIR", &self.state).env("CTXVIZ_NO_GIT", "1");
        for (k, v) in env {
            cmd.env(k, v);
        }
        cmd
    }

    /// `ctxviz snapshot --json <args>`: the session id it showed, or the error.
    fn snapshot(&self, args: &[&str], env: &[(&str, &str)]) -> Result<String, String> {
        let mut argv = vec!["snapshot", "--json"];
        argv.extend_from_slice(args);
        let Output { status, stdout, stderr } = self.cmd(&argv, env).output().unwrap();
        if !status.success() {
            return Err(String::from_utf8_lossy(&stderr).into_owned());
        }
        let v: serde_json::Value = serde_json::from_slice(&stdout).unwrap();
        Ok(find_id(&v).unwrap_or_else(|| panic!("no session id in {v}")))
    }
}

/// The first synthetic session id anywhere in the snapshot JSON.
fn find_id(v: &serde_json::Value) -> Option<String> {
    match v {
        serde_json::Value::String(s) if s == synthetic_grok::SESSION_ID || s == synthetic::AGENT_ID => Some(s.clone()),
        serde_json::Value::Object(m) => m.values().find_map(find_id),
        serde_json::Value::Array(a) => a.iter().find_map(find_id),
        _ => None,
    }
}

/// Set the mtime of `db` (and its WAL, when present) to `secs_ago` seconds ago.
fn age(db: &Path, secs_ago: u64) {
    // One base time per process, so two calls with the same age give the same mtime.
    static BASE: std::sync::OnceLock<SystemTime> = std::sync::OnceLock::new();
    let t = *BASE.get_or_init(SystemTime::now) - Duration::from_secs(secs_ago);
    for p in [db.to_path_buf(), PathBuf::from(format!("{}-wal", db.display()))] {
        if let Ok(f) = std::fs::File::options().write(true).open(&p) {
            f.set_modified(t).unwrap();
        }
    }
}

const GROK: &str = synthetic_grok::SESSION_ID;
const CURSOR: &str = synthetic::AGENT_ID;

#[test]
fn chat_accepts_grok_id_dir_and_file() {
    let (h, g, _) = Home::new("select-chat", true, false);
    let g = g.unwrap();
    let dir = g.parent().unwrap().to_str().unwrap().to_string();
    for chat in [GROK, dir.as_str(), g.to_str().unwrap()] {
        assert_eq!(h.snapshot(&["--chat", chat], &[]).as_deref(), Ok(GROK), "{chat}");
    }
    // A Grok id is not looked up as a Cursor agent with --source cursor.
    let err = h.snapshot(&["--chat", GROK, "--source", "cursor"], &[]).unwrap_err();
    assert!(err.contains("no Cursor session with id"), "{err}");
    let err = h.snapshot(&["--chat", "00000000-0000-4000-8000-000000000000"], &[]).unwrap_err();
    assert!(err.contains("no Grok or Cursor session with id"), "{err}");
    let empty = h.home.join("empty-dir");
    std::fs::create_dir_all(&empty).unwrap();
    let err = h.snapshot(&["--chat", empty.to_str().unwrap()], &[]).unwrap_err();
    assert!(err.contains("has no session.sqlite or store.db"), "{err}");
}

#[test]
fn chat_id_finds_cursor_agent_too() {
    let (h, _, _) = Home::new("select-chat-both", true, true);
    assert_eq!(h.snapshot(&["--chat", CURSOR], &[]).as_deref(), Ok(CURSOR));
    assert_eq!(h.snapshot(&["--chat", GROK], &[]).as_deref(), Ok(GROK));
}

#[test]
fn default_picks_the_newest_session_of_the_workspace() {
    let (h, g, c) = Home::new("select-default-both", true, true);
    let (g, c) = (g.unwrap(), c.unwrap());
    // Grok older than Cursor: Cursor.
    age(&g, 600);
    age(&c, 10);
    assert_eq!(h.snapshot(&[], &[]).as_deref(), Ok(CURSOR));
    assert_eq!(h.snapshot(&["--cwd", h.home.to_str().unwrap()], &[]).as_deref(), Ok(CURSOR));
    // --source and CTXVIZ_SOURCE narrow; the flag wins over the env.
    assert_eq!(h.snapshot(&["--source", "grok"], &[]).as_deref(), Ok(GROK));
    assert_eq!(h.snapshot(&[], &[("CTXVIZ_SOURCE", "grok")]).as_deref(), Ok(GROK));
    assert_eq!(h.snapshot(&["--source", "cursor"], &[("CTXVIZ_SOURCE", "grok")]).as_deref(), Ok(CURSOR));
    // Cursor older than Grok: Grok.
    age(&g, 5);
    age(&c, 600);
    assert_eq!(h.snapshot(&[], &[]).as_deref(), Ok(GROK));
    // A tie goes to Grok.
    age(&g, 100);
    age(&c, 100);
    assert_eq!(h.snapshot(&[], &[]).as_deref(), Ok(GROK));
    // Grok ranks by the latest of updatedAtMs and the file times: a fresh
    // updatedAtMs lifts an old database ...
    age(&g, 3600);
    age(&c, 10);
    write_grok_meta(&g, &grok_meta(GROK, &h.home, Some(now_ms())));
    assert_eq!(h.snapshot(&[], &[]).as_deref(), Ok(GROK));
    // ... and a fresh database lifts a stale updatedAtMs.
    write_grok_meta(&g, &grok_meta(GROK, &h.home, Some(now_ms() - 3_600_000)));
    age(&g, 1);
    assert_eq!(h.snapshot(&[], &[]).as_deref(), Ok(GROK));
    // Both stale: Cursor.
    age(&g, 3600);
    assert_eq!(h.snapshot(&[], &[]).as_deref(), Ok(CURSOR));
    // A future updatedAtMs is ignored, not trusted: the file times decide.
    write_grok_meta(&g, &grok_meta(GROK, &h.home, Some(now_ms() + 3_600_000)));
    assert_eq!(h.snapshot(&[], &[]).as_deref(), Ok(CURSOR));
    write_grok_meta(&g, &grok_meta(GROK, &h.home, None));
    let err = h.snapshot(&[], &[("CTXVIZ_SOURCE", "claude")]).unwrap_err();
    assert!(err.contains("is not cursor or grok"), "{err}");
}

#[test]
fn cursor_only_user_without_grok_home() {
    let (h, _, _) = Home::new("select-cursor-only", false, true);
    assert!(!h.home.join(".grok").exists());
    assert_eq!(h.snapshot(&[], &[]).as_deref(), Ok(CURSOR));
    assert_eq!(h.snapshot(&["--latest"], &[]).as_deref(), Ok(CURSOR));
    // Another workspace: the Cursor error as before, no Grok mention.
    let other = h.home.join("other");
    std::fs::create_dir_all(&other).unwrap();
    let err = h.snapshot(&["--cwd", other.to_str().unwrap()], &[]).unwrap_err();
    assert!(err.contains("no cursor-agent chats for") && !err.contains("Grok"), "{err}");
    assert_eq!(err.matches("--latest").count(), 1, "{err}");
    // A Cursor resolution error is surfaced, not swallowed.
    let bad = [("CURSOR_CONFIG_DIR", "relative/dir")];
    for args in [&[][..], &["--latest"], &["--chat", CURSOR]] {
        let err = h.snapshot(args, &bad).unwrap_err();
        assert!(err.contains("$CURSOR_CONFIG_DIR is not an absolute path"), "{args:?}: {err}");
    }
}

#[test]
fn grok_session_of_another_workspace_is_not_chosen() {
    let (h, g, c) = Home::new("select-other-ws", true, true);
    let (g, c) = (g.unwrap(), c.unwrap());
    let elsewhere = h.home.join("elsewhere");
    std::fs::create_dir_all(&elsewhere).unwrap();
    // The Grok session is newer but belongs to another project.
    write_grok_meta(&g, &grok_meta(GROK, &elsewhere, Some(now_ms())));
    age(&c, 600);
    assert_eq!(h.snapshot(&[], &[]).as_deref(), Ok(CURSOR));
    assert_eq!(h.snapshot(&["--latest"], &[]).as_deref(), Ok(GROK));
    assert_eq!(h.snapshot(&["--cwd", elsewhere.to_str().unwrap()], &[]).as_deref(), Ok(GROK));
    // Without the Cursor chat: an error naming the workspace, not the other session.
    std::fs::remove_file(&c).unwrap();
    let err = h.snapshot(&[], &[]).unwrap_err();
    assert!(err.contains("no Grok session for workspace") && err.contains(h.home.to_str().unwrap()), "{err}");
    assert_eq!(err.matches("--latest").count(), 1, "{err}");
    // It points at the session in a subdirectory.
    let hint =
        format!("1 Grok session is in a parent or subdirectory of the workspace, nearest {}", elsewhere.display());
    assert!(err.contains(&hint), "{err}");
    // A parent of the session's workspace does not count either, but is hinted.
    let child = elsewhere.join("child");
    write_grok_meta(&g, &grok_meta(GROK, &child, None));
    std::fs::create_dir_all(child.join("sub")).unwrap();
    let err = h.snapshot(&["--cwd", elsewhere.to_str().unwrap()], &[]).unwrap_err();
    assert!(err.contains(&format!("nearest {}; cd there or pass --cwd", child.display())), "{err}");
    // Nor does a subdirectory of it.
    let err = h.snapshot(&["--cwd", child.join("sub").to_str().unwrap()], &[]).unwrap_err();
    assert!(err.contains(&format!("nearest {};", child.display())), "{err}");
    // An unrelated workspace gets no hint.
    let err = h.snapshot(&["--cwd", h.state.to_str().unwrap()], &[]).unwrap_err();
    assert!(!err.contains("parent or subdirectory"), "{err}");
    // A symlinked spelling of the workspace matches.
    let link = h.home.join("link");
    std::os::unix::fs::symlink(elsewhere.join("child"), &link).unwrap();
    assert_eq!(h.snapshot(&["--cwd", link.to_str().unwrap()], &[]).as_deref(), Ok(GROK));
}

#[test]
fn reading_a_session_does_not_change_the_ranking() {
    let (h, g, c) = Home::new("select-read-rank", true, true);
    let (g, c) = (g.unwrap(), c.unwrap());
    let wal = PathBuf::from(format!("{}-wal", g.display()));
    assert!(!wal.exists(), "the builder closed the session cleanly");
    age(&g, 600);
    age(&c, 10);
    assert_eq!(h.snapshot(&[], &[]).as_deref(), Ok(CURSOR));
    // Reading the older Grok session creates an empty -wal beside it.
    assert_eq!(h.snapshot(&["--chat", GROK], &[]).as_deref(), Ok(GROK));
    assert!(wal.exists() && std::fs::metadata(&wal).unwrap().len() == 0);
    assert_eq!(h.snapshot(&[], &[]).as_deref(), Ok(CURSOR));
    assert_eq!(h.snapshot(&["--latest"], &[]).as_deref(), Ok(CURSOR));
}

#[test]
fn session_dir_without_sqlite_is_skipped() {
    let (h, _, c) = Home::new("select-no-sqlite", false, true);
    let dir = h.home.join(".grok/agent-host/sessions").join(GROK);
    std::fs::create_dir_all(&dir).unwrap();
    write_grok_meta(&dir.join("session.sqlite"), &grok_meta(GROK, &h.home, Some(now_ms())));
    age(&c.unwrap(), 600);
    assert_eq!(h.snapshot(&[], &[]).as_deref(), Ok(CURSOR));
    assert_eq!(h.snapshot(&["--latest"], &[]).as_deref(), Ok(CURSOR));
    let err = h.snapshot(&["--source", "grok"], &[]).unwrap_err();
    assert!(err.contains("no Grok sessions in"), "{err}");
}

#[test]
fn cwd_with_source_grok_applies_the_workspace() {
    let (h, _, _) = Home::new("select-cwd-grok", true, false);
    let other = h.home.join("other");
    std::fs::create_dir_all(&other).unwrap();
    let home = h.home.to_str().unwrap();
    assert_eq!(h.snapshot(&["--cwd", home, "--source", "grok"], &[]).as_deref(), Ok(GROK));
    let err = h.snapshot(&["--cwd", other.to_str().unwrap(), "--source", "grok"], &[]).unwrap_err();
    assert!(err.contains("no Grok session for workspace") && err.contains("--latest"), "{err}");
    // --latest overrides --cwd.
    assert_eq!(h.snapshot(&["--cwd", other.to_str().unwrap(), "--latest"], &[]).as_deref(), Ok(GROK));
}

#[test]
fn grok_only_user_gets_one_general_latest_hint() {
    // No ~/.cursor at all: the error does not talk about Cursor chats.
    let (h, g, _) = Home::new("select-grok-only", true, false);
    assert!(!h.home.join(".cursor").exists());
    let other = h.home.join("other");
    std::fs::create_dir_all(&other).unwrap();
    for extra in [&[][..], &["--source", "grok"]] {
        let mut args = vec!["--cwd", other.to_str().unwrap()];
        args.extend_from_slice(extra);
        let err = h.snapshot(&args, &[]).unwrap_err();
        assert!(err.contains("no Grok session for workspace") && !err.contains("cursor-agent"), "{extra:?}: {err}");
        assert_eq!(err.matches("--latest").count(), 1, "{extra:?}: {err}");
        assert!(err.contains("pass --latest for the newest session of any workspace"), "{err}");
    }
    // --source cursor still reports the missing Cursor chats, with its own hint.
    let err = h.snapshot(&["--cwd", other.to_str().unwrap(), "--source", "cursor"], &[]).unwrap_err();
    assert!(err.contains("no cursor-agent chats for") && !err.contains("Grok"), "{err}");
    assert_eq!(err.matches("--latest").count(), 1, "{err}");
    // A very long nearest workspace is cut in the hint.
    let deep = other.join("d".repeat(300)).join("project");
    write_grok_meta(g.as_ref().unwrap(), &grok_meta(GROK, &deep, None));
    let err = h.snapshot(&["--cwd", other.to_str().unwrap()], &[]).unwrap_err();
    assert!(err.contains("1 Grok session is in a parent or subdirectory") && err.contains("..."), "{err}");
    assert!(!err.contains(&"d".repeat(300)) && err.contains("d/project; cd there"), "{err}");
    assert_eq!(err.matches("--latest").count(), 1, "{err}");
}

#[test]
fn chat_id_wins_over_a_same_named_local_folder() {
    let (h, g, c) = Home::new("select-chat-folder", true, true);
    // Folders named like the ids in the cwd, without a session database.
    for id in [GROK, CURSOR] {
        std::fs::create_dir_all(h.home.join(id)).unwrap();
        assert_eq!(h.snapshot(&["--chat", id], &[]).as_deref(), Ok(id));
    }
    // A bare name is a path when the folder holds a session database.
    let local = h.home.join("local");
    std::fs::create_dir_all(&local).unwrap();
    std::fs::copy(g.as_ref().unwrap(), local.join("session.sqlite")).unwrap();
    assert_eq!(h.snapshot(&["--chat", "local"], &[]).as_deref(), Ok(GROK));
    // A file or dir of the other source than --source is an error.
    let c = c.unwrap();
    let err = h.snapshot(&["--chat", c.to_str().unwrap(), "--source", "grok"], &[]).unwrap_err();
    assert!(err.contains("is a Cursor session, but --source is Grok"), "{err}");
    let err = h.snapshot(&["--chat", g.as_ref().unwrap().to_str().unwrap(), "--source", "cursor"], &[]).unwrap_err();
    assert!(err.contains("is a Grok session, but --source is Cursor"), "{err}");
    let err = h.snapshot(&["--chat", "local", "--source", "cursor"], &[]).unwrap_err();
    assert!(err.contains("holds no Cursor session"), "{err}");
    // An inherited CTXVIZ_SOURCE yields to an explicit --chat path (the Kitty
    // split launches `tui --chat <store>` with the parent's environment).
    let g = g.unwrap();
    assert_eq!(h.snapshot(&["--chat", c.to_str().unwrap()], &[("CTXVIZ_SOURCE", "grok")]).as_deref(), Ok(CURSOR));
    assert_eq!(h.snapshot(&["--chat", g.to_str().unwrap()], &[("CTXVIZ_SOURCE", "cursor")]).as_deref(), Ok(GROK));
    assert_eq!(h.snapshot(&["--chat", "local"], &[("CTXVIZ_SOURCE", "cursor")]).as_deref(), Ok(GROK));
    // An invalid CTXVIZ_SOURCE is ignored with --chat (path or id), but
    // stays an error without it, and an invalid --source flag is an error.
    let g_dir = g.parent().unwrap().to_str().unwrap();
    for chat in [c.to_str().unwrap(), g.to_str().unwrap(), g_dir, GROK, CURSOR] {
        let want = if chat == c.to_str().unwrap() || chat == CURSOR { CURSOR } else { GROK };
        assert_eq!(h.snapshot(&["--chat", chat], &[("CTXVIZ_SOURCE", "bogus")]).as_deref(), Ok(want), "{chat}");
    }
    let err = h.snapshot(&["--latest"], &[("CTXVIZ_SOURCE", "bogus")]).unwrap_err();
    assert!(err.contains("is not cursor or grok"), "{err}");
    let err = h.snapshot(&["--chat", GROK, "--source", "bogus"], &[]).unwrap_err();
    assert!(err.contains("bogus"), "{err}");
    // The flag still wins over the env and still conflicts.
    let err = h.snapshot(&["--chat", g.to_str().unwrap(), "--source", "cursor"], &[("CTXVIZ_SOURCE", "grok")]);
    assert!(err.unwrap_err().contains("is a Grok session, but --source is Cursor"));
}

#[test]
fn chat_id_source_env_is_a_preference_and_the_flag_a_constraint() {
    let (h, g, _) = Home::new("select-chat-id-pref", true, true);
    // A valid CTXVIZ_SOURCE of the other source falls through to the session.
    assert_eq!(h.snapshot(&["--chat", GROK], &[("CTXVIZ_SOURCE", "cursor")]).as_deref(), Ok(GROK));
    assert_eq!(h.snapshot(&["--chat", CURSOR], &[("CTXVIZ_SOURCE", "grok")]).as_deref(), Ok(CURSOR));
    // The flag searches only its source, with or without the env.
    let err = h.snapshot(&["--chat", GROK, "--source", "cursor"], &[]).unwrap_err();
    assert!(err.contains(&format!("no Cursor session with id {GROK}")), "{err}");
    let err = h.snapshot(&["--chat", CURSOR, "--source", "grok"], &[("CTXVIZ_SOURCE", "cursor")]).unwrap_err();
    assert!(err.contains(&format!("no Grok session with id {CURSOR}")), "{err}");
    // An id found in neither source names both.
    let missing = "00000000-0000-4000-8000-00000000dead";
    let err = h.snapshot(&["--chat", missing], &[("CTXVIZ_SOURCE", "cursor")]).unwrap_err();
    assert!(err.contains(&format!("no Grok or Cursor session with id {missing}")), "{err}");
    // An id in both sources: the env source is tried first. The Grok copy
    // under the Cursor id still shows the Grok session id.
    let g = g.unwrap();
    let twin = g.parent().unwrap().with_file_name(CURSOR);
    std::fs::create_dir_all(&twin).unwrap();
    std::fs::copy(&g, twin.join("session.sqlite")).unwrap();
    assert_eq!(h.snapshot(&["--chat", CURSOR], &[]).as_deref(), Ok(GROK));
    assert_eq!(h.snapshot(&["--chat", CURSOR], &[("CTXVIZ_SOURCE", "grok")]).as_deref(), Ok(GROK));
    assert_eq!(h.snapshot(&["--chat", CURSOR], &[("CTXVIZ_SOURCE", "cursor")]).as_deref(), Ok(CURSOR));
    assert_eq!(h.snapshot(&["--chat", CURSOR, "--source", "cursor"], &[]).as_deref(), Ok(CURSOR));
}

#[test]
fn hostile_meta_json_is_ignored() {
    let (h, g, _) = Home::new("select-hostile-meta", true, false);
    let g = g.unwrap();
    let home = h.home.to_str().unwrap().to_string();
    let hostile = [
        // Oversized, though it names the workspace.
        format!(r#"{{"workspacePaths":["{home}"],"pad":"{}"}}"#, "x".repeat(100_000)),
        // Wrong types.
        format!(r#"{{"workspacePaths":"{home}"}}"#),
        r#"{"workspacePaths":[1,null,{"a":2}],"updatedAtMs":"soon"}"#.to_string(),
        "[1,2,3]".to_string(),
        "not json".to_string(),
        // A control character in the path.
        serde_json::json!({ "workspacePaths": [format!("{home}\u{1b}[31m")] }).to_string(),
        serde_json::json!({ "workspacePaths": [format!("{home}\n")] }).to_string(),
    ];
    for meta in &hostile {
        std::fs::write(g.with_file_name("meta.json"), meta).unwrap();
        let err = h.snapshot(&[], &[]).unwrap_err();
        assert!(err.contains("no Grok session for workspace") && !err.contains('\u{1b}'), "{err}");
        assert_eq!(h.snapshot(&["--latest"], &[]).as_deref(), Ok(GROK));
    }
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap().as_millis() as u64
}

#[test]
fn default_falls_back_to_cursor_without_grok_sessions() {
    let (h, _, _) = Home::new("select-default-cursor", false, true);
    // A Grok home without sessions does not count.
    std::fs::create_dir_all(h.home.join(".grok/agent-host/sessions")).unwrap();
    assert_eq!(h.snapshot(&[], &[]).as_deref(), Ok(CURSOR));
    let err = h.snapshot(&["--source", "grok"], &[]).unwrap_err();
    assert!(err.contains("no Grok sessions in"), "{err}");
    let (h, _, _) = Home::new("select-default-none", false, false);
    let err = h.snapshot(&[], &[]).unwrap_err();
    // No Grok home: the Cursor error alone.
    assert!(err.contains("no cursor-agent chats") && !err.contains("Grok"), "{err}");
}

#[test]
fn latest_picks_the_newest_across_sources() {
    let (h, g, c) = Home::new("select-latest", true, true);
    let (g, c) = (g.unwrap(), c.unwrap());
    age(&g, 600);
    age(&c, 10);
    assert_eq!(h.snapshot(&["--latest"], &[]).as_deref(), Ok(CURSOR));
    assert_eq!(h.snapshot(&["--latest", "--source", "grok"], &[]).as_deref(), Ok(GROK));
    age(&g, 5);
    assert_eq!(h.snapshot(&["--latest"], &[]).as_deref(), Ok(GROK));
    assert_eq!(h.snapshot(&["--latest", "--source", "cursor"], &[]).as_deref(), Ok(CURSOR));
}

fn statusline(h: &Home, payload: &serde_json::Value) -> (Option<i32>, String, String) {
    let mut child = h
        .cmd(&["statusline", "--theme", "none", "--rows", "1"], &[])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    use std::io::Write;
    child.stdin.take().unwrap().write_all(payload.to_string().as_bytes()).unwrap();
    let out = child.wait_with_output().unwrap();
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn grok_payload(sid: &str) -> serde_json::Value {
    serde_json::json!({
        "schema_version": 1,
        "session_id": sid,
        "cwd": "/",
        "model": {"id": "grok-x", "display_name": "Grok X"},
        "context_window": {"context_window_size": 256000, "context_tokens": 51200, "used_percentage": 20},
    })
}

#[test]
fn statusline_grok_payload_renders_the_breakdown() {
    let (h, g, _) = Home::new("select-statusline", true, true);
    let (code, out, err) = statusline(&h, &grok_payload(GROK));
    assert_eq!(code, Some(0), "{err}");
    // The breakdown's used tokens (3.3K), not the payload's 51.2K.
    assert!(out.contains("3.3K/256K") && !out.contains("51.2K"), "{out}");
    let cur: serde_json::Value = serde_json::from_slice(&std::fs::read(h.state.join("current.json")).unwrap()).unwrap();
    assert_eq!(cur["source"], "grok");
    assert_eq!(cur["store"].as_str().map(Path::new), Some(g.unwrap().as_path()));

    // An unknown session: the payload-only row, exit 0, no store recorded.
    let (code, out, err) = statusline(&h, &grok_payload("00000000-0000-4000-8000-000000000000"));
    assert_eq!(code, Some(0), "{err}");
    assert!(out.contains("51.2K/256K"), "{out}");
    let cur: serde_json::Value = serde_json::from_slice(&std::fs::read(h.state.join("current.json")).unwrap()).unwrap();
    assert!(cur["store"].is_null(), "{cur}");
}

#[test]
fn statusline_grok_bad_store_degrades_to_payload_row() {
    let (h, _, _) = Home::new("select-statusline-bad", false, false);
    let dir = h.home.join(".grok/agent-host/sessions").join(GROK);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("session.sqlite"), b"not a database").unwrap();
    let (code, out, err) = statusline(&h, &grok_payload(GROK));
    assert_eq!(code, Some(0), "{err}");
    assert!(out.contains("51.2K/256K"), "{out}");
    assert!(err.contains("payload-only row"), "{err}");
}
