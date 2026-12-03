//! Store selection across sources (`--chat`, `--latest`, `--source`, the
//! default) and the Grok status line breakdown, through the binary with a
//! temp `HOME` and every dir variable removed, so the real `~/.cursor` and
//! `~/.grok` are never read or written. All sessions are synthetic.

mod common;

use common::{synthetic, synthetic_grok, write_synthetic_grok_session, write_synthetic_store, TempDir};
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

/// A temp `HOME` with an optional Grok session in `~/.grok` and an optional
/// Cursor chat in `~/.cursor/chats/<md5(home)>/<agent id>/store.db`.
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
        let g = grok.then(|| write_synthetic_grok_session(&home.join(".grok")));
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
    let t = SystemTime::now() - Duration::from_secs(secs_ago);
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
fn default_prefers_grok_when_both_exist() {
    let (h, g, c) = Home::new("select-default-both", true, true);
    // Even with the Cursor chat newer, the default is Grok.
    age(&g.unwrap(), 600);
    age(&c.unwrap(), 10);
    assert_eq!(h.snapshot(&[], &[]).as_deref(), Ok(GROK));
    // --source and CTXVIZ_SOURCE override; the flag wins over the env.
    assert_eq!(h.snapshot(&["--source", "cursor"], &[]).as_deref(), Ok(CURSOR));
    assert_eq!(h.snapshot(&[], &[("CTXVIZ_SOURCE", "cursor")]).as_deref(), Ok(CURSOR));
    assert_eq!(h.snapshot(&["--source", "grok"], &[("CTXVIZ_SOURCE", "cursor")]).as_deref(), Ok(GROK));
    // --cwd is a Cursor workspace selector.
    assert_eq!(h.snapshot(&["--cwd", h.home.to_str().unwrap()], &[]).as_deref(), Ok(CURSOR));
    let err = h.snapshot(&[], &[("CTXVIZ_SOURCE", "claude")]).unwrap_err();
    assert!(err.contains("is not cursor or grok"), "{err}");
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
    assert!(err.contains("no Grok sessions in") && err.contains("no cursor-agent chats"), "{err}");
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
