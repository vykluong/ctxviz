//! `ctxviz open` and the state dir on a machine with a Grok home: the binary
//! runs with a temp `HOME` and every dir variable removed, so the real
//! `~/.cursor` and `~/.grok` are never read or written. A fake
//! `KITTY_LISTEN_ON` gets past `kitty::detect`; each run fails before any
//! kitten call, so no Kitty window is launched.

mod common;

use common::TempDir;
use std::path::Path;
use std::process::Output;

const DIR_VARS: [&str; 7] = [
    "CTXVIZ_STATE_DIR",
    "CTXVIZ_CURSOR_DIR",
    "CURSOR_CONFIG_DIR",
    "XDG_CONFIG_HOME",
    "CTXVIZ_GROK_DIR",
    "GROK_HOME",
    "KITTY_WINDOW_ID",
];

fn run_open(home: &Path, env: &[(&str, &Path)]) -> Output {
    let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_ctxviz"));
    cmd.arg("open").env("HOME", home).env("KITTY_LISTEN_ON", "unix:/nonexistent/ctxviz-test.sock");
    for k in DIR_VARS {
        cmd.env_remove(k);
    }
    for (k, v) in env {
        cmd.env(k, v);
    }
    cmd.output().unwrap()
}

fn write_grok_current(state: &Path) {
    std::fs::create_dir_all(state).unwrap();
    let cur = serde_json::json!({
        "session_id": "grok-session-1",
        "store": null,
        "cwd": "/",
        "kitty_window_id": null,
        "model": null,
        "ts": 1,
        "source": "grok",
        "grok_dir": "/h/.grok",
    });
    std::fs::write(state.join("current.json"), cur.to_string()).unwrap();
}

fn assert_grok_message(out: &Output) {
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("Grok session grok-session-1 has no session.sqlite"), "{stderr}");
    assert!(!stderr.contains("no store path"), "{stderr}");
}

#[test]
fn open_on_grok_session_gives_source_aware_message() {
    let root = TempDir::new("grok-open-state-env");
    let state = root.0.join("state");
    write_grok_current(&state);
    let out = run_open(&root.0.join("home"), &[("CTXVIZ_STATE_DIR", &state)]);
    assert_grok_message(&out);
    let log = std::fs::read_to_string(state.join("open.log")).unwrap();
    assert!(log.contains("Grok session grok-session-1 has no session.sqlite"), "{log}");
}

#[test]
fn grok_only_home_uses_grok_state_dir() {
    // No ~/.cursor, a ~/.grok: current.json and open.log live in ~/.grok/ctxviz
    // and ~/.cursor is never created.
    let root = TempDir::new("grok-open-grok-only");
    let home = root.0.join("home");
    write_grok_current(&home.join(".grok/ctxviz"));
    let out = run_open(&home, &[]);
    assert_grok_message(&out);
    assert!(home.join(".grok/ctxviz/open.log").is_file());
    assert!(!home.join(".cursor").exists());
}

#[test]
fn cursor_home_still_finds_the_grok_state_dir() {
    // Both dirs on disk: the state dir stays ~/.cursor/ctxviz (open.log goes
    // there), but a status line that resolved ~/.grok/ctxviz (its environment
    // had an XDG_CONFIG_HOME without a cursor dir) is still followed.
    let root = TempDir::new("grok-open-both");
    let home = root.0.join("home");
    std::fs::create_dir_all(home.join(".cursor")).unwrap();
    write_grok_current(&home.join(".grok/ctxviz"));
    let out = run_open(&home, &[]);
    assert_grok_message(&out);
    assert!(home.join(".cursor/ctxviz/open.log").is_file());
    assert!(!home.join(".grok/ctxviz/open.log").exists());
}

#[test]
fn open_reads_the_xdg_state_dir_and_the_home_one() {
    // The shell has XDG_CONFIG_HOME (with a cursor dir), the status line did
    // not: current.json is in ~/.cursor/ctxviz, the state dir resolves under
    // XDG, and open still finds the session.
    let root = TempDir::new("grok-open-xdg-reader");
    let home = root.0.join("home");
    let xdg = root.0.join("xdg");
    std::fs::create_dir_all(xdg.join("cursor")).unwrap();
    write_grok_current(&home.join(".cursor/ctxviz"));
    let out = run_open(&home, &[("XDG_CONFIG_HOME", &xdg)]);
    assert_grok_message(&out);
    assert!(xdg.join("cursor/ctxviz/open.log").is_file());
}

#[test]
fn state_dir_override_reads_no_other_candidate() {
    // CTXVIZ_STATE_DIR is absolute: a current.json elsewhere is not read.
    let root = TempDir::new("grok-open-override");
    let home = root.0.join("home");
    write_grok_current(&home.join(".grok/ctxviz"));
    let state = root.0.join("state");
    let out = run_open(&home, &[("CTXVIZ_STATE_DIR", &state)]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("state/current.json missing or unreadable"), "{stderr}");
}

#[test]
fn ctxviz_grok_dir_picks_the_grok_state_dir() {
    // CTXVIZ_GROK_DIR names the Grok home when ~/.cursor is missing.
    let root = TempDir::new("grok-open-grok-env");
    let home = root.0.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let grok = root.0.join("grok-home");
    write_grok_current(&grok.join("ctxviz"));
    let out = run_open(&home, &[("CTXVIZ_GROK_DIR", &grok)]);
    assert_grok_message(&out);
    assert!(!home.join(".cursor").exists() && !home.join(".grok").exists());
}
