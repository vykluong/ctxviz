//! The Grok section of `ctxviz doctor` and the severity rules between the
//! Cursor and Grok setups. Each test runs the binary as a child process with
//! `HOME` set to a temp dir and the dir variables removed, so neither the real
//! `~/.cursor` nor the real `~/.grok` is read.

mod common;

use common::TempDir;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const BIN: &str = env!("CARGO_BIN_EXE_ctxviz");

const DIR_VARS: [&str; 7] = [
    "CTXVIZ_CURSOR_DIR",
    "CURSOR_CONFIG_DIR",
    "XDG_CONFIG_HOME",
    "CTXVIZ_STATE_DIR",
    "KITTY_LISTEN_ON",
    "CTXVIZ_GROK_DIR",
    "GROK_HOME",
];

/// `ctxviz doctor --latest` with `HOME=home`, the dir variables removed, and
/// `env` set on top. The output must be clean.
fn doctor(home: &Path, env: &[(&str, &std::ffi::OsStr)]) -> (i32, String) {
    let mut cmd = Command::new(BIN);
    cmd.args(["doctor", "--latest"]).env("HOME", home).current_dir(home);
    for k in DIR_VARS {
        cmd.env_remove(k);
    }
    for (k, v) in env {
        cmd.env(k, v);
    }
    let Output { status, stdout, stderr } = cmd.output().unwrap();
    let text = String::from_utf8(stdout).unwrap();
    assert!(stderr.is_empty(), "{}", String::from_utf8_lossy(&stderr));
    assert!(ctxviz::text::is_clean(&text), "{text:?}");
    (status.code().unwrap(), text)
}

/// The lines after the blank line that starts the Grok section, up to the
/// store lines.
fn grok_section(text: &str) -> String {
    let start = text.find("\nCTXVIZ_GROK_DIR: ").expect(text) + 1;
    let rest = &text[start..];
    // The section ends where the store report starts (or says there is none).
    let end = ["INFO: no store:", "\nstore: "].iter().filter_map(|m| rest.find(m)).min().unwrap_or(rest.len());
    rest[..end].to_string()
}

fn warns(text: &str) -> usize {
    text.lines().filter(|l| l.starts_with("WARN: ")).count()
}

/// `HOME` and the temp root that owns it.
fn home(name: &str) -> (TempDir, PathBuf) {
    let root = TempDir::new(name);
    let home = root.join("home");
    std::fs::create_dir_all(&home).unwrap();
    (root, home)
}

/// `~/.cursor` with a status line that runs [`BIN`] and an empty chats dir.
fn cursor_configured(home: &Path) {
    let cursor = home.join(".cursor");
    std::fs::create_dir_all(cursor.join("chats")).unwrap();
    let config = serde_json::json!({ "statusLine": { "type": "command", "command": format!("{BIN} statusline") } });
    std::fs::write(cursor.join("cli-config.json"), config.to_string()).unwrap();
}

/// `~/.grok/config.toml` with `body`.
fn grok_config(home: &Path, body: &str) -> PathBuf {
    let grok = home.join(".grok");
    std::fs::create_dir_all(&grok).unwrap();
    let path = grok.join("config.toml");
    std::fs::write(&path, body).unwrap();
    path
}

fn status_line(command: &str) -> String {
    format!("[ui]\ntheme = \"auto\"\n\n[ui.status_line]\ntype = \"command\"\ncommand = {}\n", toml_str(command))
}

/// `s` as a TOML basic string; controls are `\u` escapes, so the parsed value
/// still holds them.
fn toml_str(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            c if c.is_control() => out.push_str(&format!("\\u{:04X}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

#[test]
fn no_grok_home_is_info_and_creates_nothing() {
    let (_root, home) = home("doctor-grok-none");
    cursor_configured(&home);
    let (code, text) = doctor(&home, &[]);
    assert_eq!(code, 0, "{text}");
    let g = grok_section(&text);
    assert!(g.contains("CTXVIZ_GROK_DIR: -\nGROK_HOME: -\n"), "{g}");
    assert!(g.contains(&format!("grok home: {}/.grok (from ~/.grok)", home.display())), "{g}");
    assert!(g.contains("INFO: grok home") && g.contains("does not exist"), "{g}");
    assert!(g.contains("INFO: current.json names no source yet"), "{g}");
    assert_eq!(warns(&g), 0, "{g}");
    assert!(!home.join(".grok").exists());
}

#[test]
fn neither_configured_keeps_cursor_warnings() {
    let (_root, home) = home("doctor-grok-neither");
    let (code, text) = doctor(&home, &[]);
    assert_eq!(code, 1, "{text}");
    // Today's Cursor output, unchanged.
    assert!(text.contains(&format!("WARN: cursor dir {}/.cursor is not a directory", home.display())), "{text}");
    assert!(text.contains("cli-config.json is missing, so no statusLine"), "{text}");
    assert!(text.contains("WARN: chats dir"), "{text}");
    assert_eq!(warns(&grok_section(&text)), 0, "{text}");
    // Read-only: neither home is created.
    assert!(!home.join(".grok").exists() && !home.join(".cursor").exists());
}

#[test]
fn grok_only_demotes_missing_cursor_setup() {
    let (_root, home) = home("doctor-grok-only");
    grok_config(&home, &status_line(&format!("{BIN} statusline")));
    let (code, text) = doctor(&home, &[]);
    assert_eq!(code, 0, "{text}");
    assert_eq!(warns(&text), 0, "{text}");
    // Same wording, INFO instead of WARN.
    assert!(text.contains(&format!("INFO: cursor dir {}/.cursor is not a directory", home.display())), "{text}");
    assert!(text.contains("INFO: ") && text.contains("cli-config.json is missing, so no statusLine"), "{text}");
    assert!(text.contains("INFO: chats dir"), "{text}");
    let g = grok_section(&text);
    assert!(g.contains("OK: [ui.status_line] in") && g.contains("runs this binary"), "{g}");
    assert!(g.contains("INFO: Grok reads [ui.status_line] only at startup"), "{g}");
    assert!(g.contains("INFO: no grok sessions dir"), "{g}");
    assert!(!home.join(".cursor").exists());

    // A broken Cursor config is a problem, not a missing setup: still WARN.
    std::fs::create_dir_all(home.join(".cursor/chats")).unwrap();
    std::fs::write(home.join(".cursor/cli-config.json"), b"{not json").unwrap();
    let (code, text) = doctor(&home, &[]);
    assert_eq!(code, 1, "{text}");
    assert!(text.contains("WARN: ") && text.contains("is not a JSON object"), "{text}");
}

#[test]
fn cursor_only_keeps_missing_grok_setup_info() {
    let (_root, home) = home("doctor-grok-cursor-only");
    cursor_configured(&home);
    // A Grok home without a config, then a config without a status line.
    std::fs::create_dir_all(home.join(".grok")).unwrap();
    let (code, text) = doctor(&home, &[]);
    assert_eq!(code, 0, "{text}");
    let g = grok_section(&text);
    assert!(g.contains("INFO: ") && g.contains("config.toml is missing, so no [ui.status_line]"), "{g}");
    assert!(g.contains("  [ui.status_line]\n  type = \"command\"\n"), "{g}");
    assert!(g.contains(&format!("  command = \"{BIN} statusline\"\n  padding = 2\n")), "{g}");

    grok_config(&home, "[ui]\ntheme = \"auto\"\n");
    let (code, text) = doctor(&home, &[]);
    assert_eq!(code, 0, "{text}");
    assert!(grok_section(&text).contains("config.toml has no [ui.status_line]"), "{text}");

    grok_config(&home, "[ui.status_line]\ntype = \"builtin\"\n");
    let (code, text) = doctor(&home, &[]);
    assert_eq!(code, 0, "{text}");
    assert!(grok_section(&text).contains("type in") && text.contains("is \"builtin\", so Grok does not run"), "{text}");
}

#[test]
fn wrapper_command_is_info() {
    let (root, home) = home("doctor-grok-wrapper");
    cursor_configured(&home);
    let script = root.join("capture.sh");
    std::fs::write(&script, "#!/bin/sh\nexec ctxviz statusline\n").unwrap();
    grok_config(&home, &status_line(&format!("{} --flag", script.display())));
    let (code, text) = doctor(&home, &[]);
    assert_eq!(code, 0, "{text}");
    let g = grok_section(&text);
    let want =
        format!("runs \"{} --flag\", not this binary directly (a wrapper script or another program)", script.display());
    assert!(g.contains("INFO: [ui.status_line] in") && g.contains(&want), "{g}");
    assert!(g.contains("only at startup"), "{g}");

    // A program behind a variable needs a shell to resolve: INFO, not WARN.
    grok_config(&home, &status_line("$HOME/bin/x statusline"));
    let (code, text) = doctor(&home, &[]);
    assert_eq!(code, 0, "{text}");
    assert!(text.contains("doctor cannot resolve its program without a shell"), "{text}");
}

#[test]
fn bare_name_and_tilde_resolve_to_this_binary() {
    let (root, home) = home("doctor-grok-resolve");
    let bin = home.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::os::unix::fs::symlink(BIN, bin.join("ctxviz")).unwrap();
    grok_config(&home, &status_line("ctxviz statusline"));
    let (code, text) = doctor(&home, &[("PATH", bin.as_os_str())]);
    assert_eq!(code, 0, "{text}");
    assert!(grok_section(&text).contains("runs this binary"), "{text}");

    grok_config(&home, &status_line("~/bin/ctxviz statusline"));
    let (code, text) = doctor(&home, &[]);
    assert_eq!(code, 0, "{text}");
    assert!(grok_section(&text).contains("runs this binary"), "{text}");

    // This binary without the subcommand, and another ctxviz.
    grok_config(&home, &status_line(&format!("{BIN} snapshot")));
    let (code, text) = doctor(&home, &[]);
    assert_eq!(code, 1, "{text}");
    assert!(text.contains("without the statusline subcommand"), "{text}");
    let other = root.join("other/ctxviz");
    std::fs::create_dir_all(other.parent().unwrap()).unwrap();
    std::fs::write(&other, b"").unwrap();
    grok_config(&home, &status_line(&format!("{} statusline", other.display())));
    let (code, text) = doctor(&home, &[]);
    assert_eq!(code, 1, "{text}");
    assert!(text.contains(&format!("runs \"{}\", not this binary \"{BIN}\"", other.display())), "{text}");
}

#[test]
fn explicit_cursor_override_keeps_warnings_with_grok() {
    let (root, home) = home("doctor-grok-explicit");
    grok_config(&home, &status_line(&format!("{BIN} statusline")));
    let missing = root.join("no/such/cursor");
    let xdg = root.join("xdg");
    let empty = root.join("empty-cursor");
    std::fs::create_dir_all(&empty).unwrap();
    let cases: [(&str, &std::ffi::OsStr, &str); 5] = [
        ("CTXVIZ_CURSOR_DIR", "relative/x".as_ref(), "WARN: no cursor dir: "),
        ("CTXVIZ_CURSOR_DIR", missing.as_os_str(), "is not a directory"),
        ("CURSOR_CONFIG_DIR", missing.as_os_str(), "is not a directory"),
        ("XDG_CONFIG_HOME", xdg.as_os_str(), "is not a directory"),
        // An existing explicit dir with nothing in it: the missing pieces WARN too.
        ("CTXVIZ_CURSOR_DIR", empty.as_os_str(), "cli-config.json is missing, so no statusLine"),
    ];
    for (k, v, want) in cases {
        let (code, text) = doctor(&home, &[(k, v)]);
        assert_eq!(code, 1, "{k}={v:?}: {text}");
        let line = text.lines().find(|l| l.contains(want)).unwrap_or_else(|| panic!("{k}={v:?}: {text}"));
        assert!(line.starts_with("WARN: "), "{k}={v:?}: {text}");
        assert!(!text.contains("INFO: cursor dir") && !text.contains("INFO: chats dir"), "{k}={v:?}: {text}");
        assert!(grok_section(&text).contains("runs this binary"), "{k}={v:?}: {text}");
    }
    assert!(!missing.exists() && !xdg.exists());
}

#[test]
fn bidi_controls_in_paths_are_escaped() {
    let (root, home) = home("doctor-grok-bidi");
    cursor_configured(&home);
    let other = root.join("a\u{202e}b/ctxviz");
    std::fs::create_dir_all(other.parent().unwrap()).unwrap();
    std::fs::write(&other, b"").unwrap();
    grok_config(&home, &status_line(&format!("{} statusline", other.display())));
    let (code, text) = doctor(&home, &[]);
    assert_eq!(code, 1, "{text}");
    assert!(!text.contains('\u{202e}'), "{text:?}");
    assert!(grok_section(&text).contains("a\\u{202e}b/ctxviz\", not this binary"), "{text}");
}

#[test]
fn fifo_config_does_not_block() {
    let (_root, home) = home("doctor-grok-fifo");
    cursor_configured(&home);
    let path = home.join(".grok/config.toml");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let ok = Command::new("/usr/bin/mkfifo").arg(&path).status().unwrap().success();
    assert!(ok);
    let (code, text) = doctor(&home, &[]);
    assert_eq!(code, 1, "{text}");
    assert!(text.contains("WARN: ") && text.contains("config.toml is not a regular file"), "{text}");
}

#[test]
fn malformed_toml_warns() {
    let (_root, home) = home("doctor-grok-malformed");
    cursor_configured(&home);
    grok_config(&home, "[ui.status_line\ntype = \"command\"\nsecret = \"do-not-echo\"\n");
    let (code, text) = doctor(&home, &[]);
    assert_eq!(code, 1, "{text}");
    let g = grok_section(&text);
    assert_eq!(warns(&g), 1, "{g}");
    assert!(g.contains("config.toml is not valid TOML: "), "{g}");
    // Only the error's first line: the file's text is not echoed.
    assert!(!g.contains("do-not-echo"), "{g}");

    // A status_line that is not a table, and a non-string type.
    for (body, want) in [
        ("[ui]\nstatus_line = 3\n", "[ui.status_line] in"),
        ("ui = 1\n", "is not a table"),
        ("[ui.status_line]\ntype = 7\n", "type in"),
    ] {
        grok_config(&home, body);
        let (code, text) = doctor(&home, &[]);
        assert_eq!(code, 1, "{body}: {text}");
        assert!(grok_section(&text).contains(want), "{body}: {text}");
    }
}

#[test]
fn hostile_strings_are_sanitized() {
    let (_root, home) = home("doctor-grok-hostile");
    cursor_configured(&home);
    for body in [
        status_line("/no\u{1b}]52;c;QUJD\u{7}where/ctxviz statusline"),
        status_line("/x\u{9b}31m\u{2028}y statusline"),
        status_line("$(printf '\\033[2J') statusline"),
        "[ui.status_line]\ntype = \"text\\u001b[31m\\u2029\"\ncommand = \"x\"\n".to_string(),
        status_line(&"A".repeat(5000)),
    ] {
        grok_config(&home, &body);
        // `doctor` asserts the whole output is clean.
        let (_, text) = doctor(&home, &[]);
        let g = grok_section(&text);
        assert!(g.lines().all(|l| l.len() < 1000), "{g}");
        assert!(g.contains("[ui.status_line]"), "{g}");
    }
}

#[test]
fn oversized_or_irregular_config_warns() {
    let (_root, home) = home("doctor-grok-oversized");
    cursor_configured(&home);
    let path = grok_config(&home, "");
    let mut big = status_line(&format!("{BIN} statusline"));
    big.push_str(&format!("# {}\n", "x".repeat(1024 * 1024)));
    std::fs::write(&path, big).unwrap();
    let (code, text) = doctor(&home, &[]);
    assert_eq!(code, 1, "{text}");
    assert!(text.contains("WARN: ") && text.contains("config.toml is unreadable or over 1 MiB"), "{text}");

    // A directory, and a dangling symlink.
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    let (code, text) = doctor(&home, &[]);
    assert_eq!(code, 1, "{text}");
    assert!(text.contains("config.toml is not a regular file"), "{text}");
    std::fs::remove_dir(&path).unwrap();
    std::os::unix::fs::symlink(home.join("nowhere"), &path).unwrap();
    let (code, text) = doctor(&home, &[]);
    assert_eq!(code, 1, "{text}");
    assert!(text.contains("config.toml is not a regular file"), "{text}");
}

#[test]
fn a_huge_sessions_dir_is_scanned_up_to_the_cap() {
    let (root, home) = home("doctor-grok-scan-cap");
    cursor_configured(&home);
    grok_config(&home, &status_line(&format!("{BIN} statusline")));
    // Stray files are cheap entries: the cap counts every entry examined.
    let sessions = home.join(".grok/agent-host/sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    for i in 0..=10_000 {
        std::fs::write(sessions.join(format!("e{i}")), b"").unwrap();
    }
    let state = root.join("state");
    std::fs::create_dir_all(&state).unwrap();
    let g = grok_section(&doctor(&home, &[("CTXVIZ_STATE_DIR", state.as_os_str())]).1);
    assert!(g.contains("(0 sessions, first 10000 sessions examined)"), "{g}");
}

#[test]
fn sessions_and_current_json_source() {
    let (root, home) = home("doctor-grok-sessions");
    cursor_configured(&home);
    grok_config(&home, &status_line(&format!("{BIN} statusline")));
    // Sessions live in agent-host/sessions/<id>/ with a session.sqlite; a
    // dir without one and a stray file are not sessions.
    let sessions = home.join(".grok/agent-host/sessions");
    for id in ["s1", "s2"] {
        std::fs::create_dir_all(sessions.join(id)).unwrap();
        std::fs::write(sessions.join(id).join("session.sqlite"), b"").unwrap();
    }
    std::fs::create_dir_all(sessions.join("no-db")).unwrap();
    std::fs::write(sessions.join("stray.txt"), b"").unwrap();
    // <grok home>/sessions holds prompt history per workspace, not sessions.
    std::fs::create_dir_all(home.join(".grok/sessions/%2Fproj/s3")).unwrap();
    let state = root.join("state");
    std::fs::create_dir_all(&state).unwrap();
    let grok_dir = home.join(".grok");
    let current = serde_json::json!({ "session_id": "s1", "ts": 1, "source": "grok", "grok_dir": grok_dir });
    std::fs::write(state.join("current.json"), current.to_string()).unwrap();
    let env = [("CTXVIZ_STATE_DIR", state.as_os_str())];
    let (_, text) = doctor(&home, &env);
    let g = grok_section(&text);
    assert!(
        g.contains("OK: grok sessions dir:") && g.contains("agent-host/sessions (2 sessions, newest written"),
        "{g}"
    );
    assert!(g.contains("OK: current.json source: grok"), "{g}");
    assert_eq!(warns(&g), 0, "{g}");

    // Written for another Grok home.
    let current = serde_json::json!({ "session_id": "s1", "ts": 1, "source": "grok", "grok_dir": "/elsewhere/.grok" });
    std::fs::write(state.join("current.json"), current.to_string()).unwrap();
    let g = grok_section(&doctor(&home, &env).1);
    assert!(g.contains("WARN: current.json was written for grok home /elsewhere/.grok"), "{g}");

    // A Cursor current.json.
    std::fs::write(state.join("current.json"), br#"{"session_id": "c1", "ts": 1}"#).unwrap();
    let g = grok_section(&doctor(&home, &env).1);
    assert!(g.contains("INFO: current.json source: cursor"), "{g}");

    // The Grok home from $GROK_HOME.
    let (_, text) = doctor(&home, &[("GROK_HOME", grok_dir.as_os_str())]);
    assert!(text.contains(&format!("grok home: {} (from $GROK_HOME)", grok_dir.display())), "{text}");
}
