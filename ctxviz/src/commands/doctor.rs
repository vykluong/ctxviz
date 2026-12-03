//! `ctxviz doctor`: setup checks (dirs, status line wiring, `current.json`),
//! then store diagnostics and a field dump of the latest root, so `schema.rs`
//! can be remapped if Cursor renumbers fields. A Grok section follows the
//! Cursor checks. Read-only, and creates nothing. Exits 1 only when a WARN
//! line was printed.

use super::StoreArgs;
use crate::build_info;
use crate::model::breakdown;
use crate::session::{self, CurrentSession, CTXVIZ_STATE_DIR_ENV};
use crate::source::grok::{self, GrokDirSource};
use crate::source::SessionStore;
use crate::store::{self, CursorDirSource};
use crate::text::sanitize_single_line;
use crate::{pb, schema};
use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

#[derive(clap::Args, Debug, Clone, Default)]
pub struct Args {
    #[command(flatten)]
    pub store: StoreArgs,
    /// Max nesting depth for the field dump.
    #[arg(long, default_value_t = 4)]
    pub depth: usize,
    /// Max entries shown per repeated field.
    #[arg(long, default_value_t = 3)]
    pub repeat: usize,
}

pub fn run(args: Args) -> anyhow::Result<i32> {
    let mut out = std::io::stdout().lock();
    // Before the store lookup, so a failed one still shows where it looked.
    let mut warns = full_setup_report(&mut out, &Setup::from_process(), &GrokSetup::from_process())?;
    match args.store.resolve() {
        Ok(path) => {
            writeln!(out)?;
            match report(&path, &args, &mut out) {
                Ok(code) => warns += usize::from(code != 0),
                Err(e) => {
                    writeln!(out, "WARN: store: {}", show(&format!("{e:#}")))?;
                    warns += 1;
                }
            }
        }
        Err(e) => writeln!(out, "INFO: no store: {}", show(&format!("{e:#}")))?,
    }
    Ok(if warns > 0 { 1 } else { 0 })
}

/// Everything [`setup_report`] reads from the process, so tests can build it
/// from temp dirs instead.
pub struct Setup {
    /// The resolved Cursor CLI config dir and which variable chose it.
    pub cursor: anyhow::Result<(PathBuf, CursorDirSource)>,
    /// Every candidate dir, the resolved one first ([`store::candidate_cursor_dirs`]).
    pub candidates: Vec<(PathBuf, CursorDirSource)>,
    pub state_dir: anyhow::Result<PathBuf>,
    /// Every dir `open` and an unpinned `tui` look for `current.json` in
    /// ([`session::candidate_state_dirs`]).
    pub state_candidates: Vec<PathBuf>,
    /// This binary, which the status line command should run.
    pub exe: Option<PathBuf>,
    /// `KITTY_LISTEN_ON` is set.
    pub in_kitty: bool,
    /// The variables that pick the dirs, as seen.
    pub vars: Vec<(&'static str, Option<OsString>)>,
    pub now: SystemTime,
}

impl Setup {
    pub fn from_process() -> Setup {
        let vars =
            [store::CTXVIZ_CURSOR_DIR_ENV, store::CURSOR_CONFIG_DIR_ENV, "XDG_CONFIG_HOME", CTXVIZ_STATE_DIR_ENV]
                .map(|k| (k, std::env::var_os(k)))
                .to_vec();
        Setup {
            cursor: store::try_cursor_dir_with_source(),
            candidates: store::candidate_cursor_dirs_from_env(),
            state_dir: session::try_state_dir(),
            state_candidates: session::candidate_state_dirs(),
            exe: std::env::current_exe().ok(),
            in_kitty: std::env::var_os("KITTY_LISTEN_ON").is_some_and(|v| !v.is_empty()),
            vars,
            now: SystemTime::now(),
        }
    }
}

/// Writes lines through [`show`] and counts the WARN ones.
struct Lines<'a> {
    out: &'a mut dyn Write,
    warns: usize,
    /// Report a missing Cursor setup as INFO: Grok is the configured agent
    /// and the Cursor dir is the unconfigured default.
    cursor_optional: bool,
}

impl Lines<'_> {
    fn line(&mut self, s: &str) -> std::io::Result<()> {
        writeln!(self.out, "{}", show(s))
    }

    fn ok(&mut self, s: &str) -> std::io::Result<()> {
        self.line(&format!("OK: {s}"))
    }

    fn info(&mut self, s: &str) -> std::io::Result<()> {
        self.line(&format!("INFO: {s}"))
    }

    fn warn(&mut self, s: &str) -> std::io::Result<()> {
        self.warns += 1;
        self.line(&format!("WARN: {s}"))
    }

    /// A missing piece of the Cursor setup: WARN, or INFO when only Grok is set up.
    fn missing(&mut self, s: &str) -> std::io::Result<()> {
        if self.cursor_optional {
            self.info(s)
        } else {
            self.warn(s)
        }
    }
}

/// "5s ago", "3m ago", "2h ago", "4d ago", or "in the future".
fn age(now: SystemTime, t: SystemTime) -> String {
    let Ok(d) = now.duration_since(t) else { return "in the future".into() };
    match d.as_secs() {
        s if s < 60 => format!("{s}s ago"),
        s if s < 3600 => format!("{}m ago", s / 60),
        s if s < 86_400 => format!("{}h ago", s / 3600),
        s => format!("{}d ago", s / 86_400),
    }
}

/// What `<dir>/cli-config.json` says about the status line.
enum CliConfig {
    Missing,
    /// Over the size cap or unreadable.
    Unreadable,
    Unparsable,
    NoStatusLine,
    StatusLine(serde_json::Value),
}

/// Reads only the `statusLine` key of `<dir>/cli-config.json`.
fn cli_config(dir: &Path) -> CliConfig {
    let path = dir.join("cli-config.json");
    if std::fs::symlink_metadata(&path).is_err() {
        return CliConfig::Missing;
    }
    let Some(bytes) = session::read_capped(&path) else { return CliConfig::Unreadable };
    match serde_json::from_slice::<serde_json::Value>(&bytes) {
        Ok(serde_json::Value::Object(mut m)) => match m.remove("statusLine") {
            Some(v) if !v.is_null() => CliConfig::StatusLine(v),
            _ => CliConfig::NoStatusLine,
        },
        _ => CliConfig::Unparsable,
    }
}

fn has_status_line(dir: &Path) -> bool {
    matches!(cli_config(dir), CliConfig::StatusLine(_))
}

/// `current.json` in `state_dir`, if readable.
fn current_in(state_dir: &Path) -> Option<CurrentSession> {
    CurrentSession::read_from(&state_dir.join("current.json"))
}

/// The candidate state dirs that hold a valid `current.json`, the resolved
/// state dir first, each dir once (compared canonicalized).
fn current_holders(s: &Setup) -> Vec<(PathBuf, CurrentSession)> {
    let mut seen: Vec<PathBuf> = Vec::new();
    let mut out = Vec::new();
    for dir in s.state_dir.iter().chain(&s.state_candidates) {
        let c = canon(dir);
        if seen.contains(&c) {
            continue;
        }
        seen.push(c);
        if let Some(cur) = current_in(dir) {
            out.push((dir.clone(), cur));
        }
    }
    out
}

/// The `current.json` that `open` and an unpinned `tui` use: the freshest
/// of [`current_holders`], by the rule of [`session::freshest_current`].
fn used_current(s: &Setup) -> Option<(PathBuf, CurrentSession)> {
    let dirs: Vec<PathBuf> = current_holders(s).into_iter().map(|(d, _)| d).collect();
    let now = s.now.duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    session::freshest_current(&dirs, now)
}

/// `p` canonicalized, or as given when that fails.
fn canon(p: &Path) -> PathBuf {
    p.canonicalize().unwrap_or_else(|_| p.to_path_buf())
}

/// The setup checks: version, variables, dirs, `cli-config.json` status line
/// wiring, other candidate dirs, chats, `current.json`, stale temp files, and
/// Kitty. Read-only. Returns how many WARN lines were written.
pub fn setup_report(out: &mut impl Write, s: &Setup) -> anyhow::Result<usize> {
    let mut l = Lines { out, warns: 0, cursor_optional: false };
    cursor_report(&mut l, s)?;
    Ok(l.warns)
}

/// [`setup_report`] followed by the Grok section. A missing Cursor setup is
/// INFO when Grok's status line runs this binary, Cursor's does not, and the
/// Cursor dir is the default `~/.cursor`. A dir chosen by a variable
/// (`$CTXVIZ_CURSOR_DIR`, `$CURSOR_CONFIG_DIR`, `$XDG_CONFIG_HOME`) says the
/// user means Cursor to work there, and a dir that cannot be resolved at all
/// is an error: both keep every Cursor WARN.
pub fn full_setup_report(out: &mut impl Write, s: &Setup, g: &GrokSetup) -> anyhow::Result<usize> {
    let grok_home = g.home.as_ref().ok().map(|(d, _)| d.as_path());
    let grok_ok = grok_home.is_some_and(|h| matches!(grok_status_line(&grok_config(h), s, g), GrokLine::RunsThis));
    let cursor_default = matches!(s.cursor, Ok((_, CursorDirSource::Home)));
    let cursor_ok = s.cursor.as_ref().is_ok_and(|(d, _)| cursor_runs_this(s, d));
    let mut l = Lines { out, warns: 0, cursor_optional: grok_ok && cursor_default && !cursor_ok };
    cursor_report(&mut l, s)?;
    writeln!(l.out)?;
    grok_report(&mut l, s, g)?;
    Ok(l.warns)
}

fn cursor_report(l: &mut Lines, s: &Setup) -> std::io::Result<()> {
    l.line(&format!("ctxviz {} ({})", build_info::VERSION, build_info::BUILD))?;
    for (k, v) in &s.vars {
        let v = v.as_ref().map_or_else(|| "-".into(), |v| v.to_string_lossy().into_owned());
        l.line(&format!("{k}: {v}"))?;
    }

    let cursor = match &s.cursor {
        Ok((dir, source)) => {
            l.line(&format!("cursor dir: {} (from {source})", dir.display()))?;
            if !dir.is_dir() {
                l.missing(&format!("cursor dir {} is not a directory", dir.display()))?;
            }
            Some(dir.as_path())
        }
        Err(e) => {
            l.missing(&format!("no cursor dir: {e:#}"))?;
            None
        }
    };
    if let Some(dir) = cursor {
        status_line(l, s, dir)?;
        other_candidates(l, s, dir)?;
        chats(l, s, &dir.join("chats"))?;
    }
    state(l, s, cursor)?;

    if s.in_kitty {
        l.ok("KITTY_LISTEN_ON set")
    } else {
        l.info("not in Kitty (ctxviz open unavailable)")
    }
}

/// The resolved dir's `cli-config.json` status line runs this binary.
fn cursor_runs_this(s: &Setup, dir: &Path) -> bool {
    let CliConfig::StatusLine(sl) = cli_config(dir) else { return false };
    let command = sl.get("command").and_then(|c| c.as_str()).unwrap_or("");
    let prog = command.split_whitespace().next().map(Path::new);
    sl.get("type").and_then(|t| t.as_str()) == Some("command")
        && prog.is_some_and(|p| p.is_file() && s.exe.as_deref().is_some_and(|e| canon(p) == canon(e)))
}

/// The resolved dir's `cli-config.json` runs this binary as its status line.
fn status_line(l: &mut Lines, s: &Setup, dir: &Path) -> std::io::Result<()> {
    let path = dir.join("cli-config.json");
    let p = path.display();
    let sl = match cli_config(dir) {
        CliConfig::Missing => {
            return l.missing(&format!(
                "{p} is missing, so no statusLine: the Cursor CLI has not used this dir, or it is the wrong dir"
            ));
        }
        CliConfig::Unreadable => return l.warn(&format!("{p} is unreadable or over 1 MiB")),
        CliConfig::Unparsable => return l.warn(&format!("{p} is not a JSON object")),
        CliConfig::NoStatusLine => {
            l.missing(&format!("{p} has no statusLine; add:"))?;
            let exe = s.exe.as_deref().map_or_else(|| "ctxviz".into(), |e| e.display().to_string());
            let block = serde_json::json!({
                "statusLine": { "type": "command", "command": format!("{exe} statusline"), "padding": 2 }
            });
            for line in serde_json::to_string_pretty(&block).unwrap_or_default().lines() {
                l.line(&format!("  {line}"))?;
            }
            return Ok(());
        }
        CliConfig::StatusLine(v) => v,
    };
    let kind = sl.get("type").and_then(|t| t.as_str()).unwrap_or("");
    if kind != "command" {
        return l.warn(&format!("statusLine.type in {p} is {kind:?}, expected \"command\""));
    }
    let command = sl.get("command").and_then(|c| c.as_str()).unwrap_or("");
    let Some(prog) = command.split_whitespace().next().map(Path::new) else {
        return l.warn(&format!("statusLine.command in {p} is empty"));
    };
    if !prog.is_file() {
        return l.warn(&format!("statusLine.command {} in {p} is not an existing file", prog.display()));
    }
    let Some(exe) = s.exe.as_deref() else {
        return l.info(&format!("statusLine in {p} runs {}; this binary's path is unknown", prog.display()));
    };
    let (got, want) = (canon(prog), canon(exe));
    if got == want {
        return l.ok(&format!("statusLine in {p} runs this binary"));
    }
    // The canonical path too, when it differs from the one given.
    let both = |given: &Path, real: &Path| {
        if given == real {
            given.display().to_string()
        } else {
            format!("{} ({})", given.display(), real.display())
        }
    };
    l.warn(&format!("statusLine in {p} runs {}, not this binary {}", both(prog, &got), both(exe, &want)))
}

/// The other candidate dirs, where the agent may really be running.
fn other_candidates(l: &mut Lines, s: &Setup, dir: &Path) -> std::io::Result<()> {
    let here_has = has_status_line(dir);
    let state = s.state_dir.as_deref().ok();
    let here_ts = state.and_then(current_in).map(|c| c.ts);
    for (other, source) in s.candidates.iter().filter(|(d, _)| d != dir) {
        l.line(&format!("other cursor dir: {} (from {source})", other.display()))?;
        if !here_has && has_status_line(other) {
            l.warn(&format!(
                "statusLine is configured in {}/cli-config.json but not in {}/cli-config.json",
                other.display(),
                dir.display()
            ))?;
        }
        let other_state = other.join("ctxviz");
        if state.is_some_and(|d| canon(d) == canon(&other_state)) {
            continue;
        }
        // A Grok session there needs no Cursor dir fix: the readers find it
        // themselves, and `state` reports it.
        let newer = |cur: &CurrentSession| {
            cur.source_kind() == Some(crate::source::SourceKind::Cursor) && here_ts.is_none_or(|t| cur.ts > t)
        };
        if current_in(&other_state).is_some_and(|cur| newer(&cur)) {
            let o = other.display();
            let r = dir.display();
            let than = match here_ts {
                Some(_) => format!("is newer than {r}/ctxviz/current.json"),
                None => format!("exists and {r} has none"),
            };
            l.warn(&format!(
                "{o}/ctxviz/current.json {than}: if agent runs under {o}, export CTXVIZ_CURSOR_DIR={o}; \
                 if it is stale, start agent once under {r} and it will be superseded"
            ))?;
        }
    }
    Ok(())
}

/// Projects and stores under the chats dir (a two-level walk).
fn chats(l: &mut Lines, s: &Setup, chats: &Path) -> std::io::Result<()> {
    let Ok(entries) = std::fs::read_dir(chats) else {
        return l.missing(&format!("chats dir {} is missing", chats.display()));
    };
    let projects: Vec<PathBuf> = entries.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect();
    let stores: Vec<PathBuf> = projects
        .iter()
        .filter_map(|p| std::fs::read_dir(p).ok())
        .flat_map(|rd| rd.flatten().map(|e| e.path().join("store.db")))
        .filter(|p| p.is_file())
        .collect();
    let summary = format!("chats dir: {} ({} projects, {} stores", chats.display(), projects.len(), stores.len());
    if stores.is_empty() {
        l.line(&format!("{summary})"))?;
        return l.info("no chat has a checkpoint yet: send one message in agent");
    }
    match stores.iter().filter_map(|p| store::last_write(p).latest()).max() {
        Some(t) => l.ok(&format!("{summary}, newest written {})", age(s.now, t))),
        None => l.ok(&format!("{summary})")),
    }
}

/// The state dir, `current.json`, and leftover temp files.
fn state(l: &mut Lines, s: &Setup, cursor: Option<&Path>) -> std::io::Result<()> {
    let dir = match &s.state_dir {
        Ok(d) => d,
        Err(e) => return l.warn(&format!("no state dir: {e:#}")),
    };
    l.line(&format!("state dir: {}", dir.display()))?;
    let path = dir.join("current.json");
    let holders = current_holders(s);
    let used = used_current(s);
    if current_in(dir).is_none() {
        if std::fs::symlink_metadata(&path).is_ok() {
            l.warn(&format!("{} is unreadable or invalid", path.display()))?;
        } else if used.is_none() {
            l.info(&format!("no {}: the status line has not run with this state dir", path.display()))?;
        }
    }
    // The status line and this shell can resolve different state dirs (an
    // XDG_CONFIG_HOME only one of them has), so name the file that is used.
    if let Some((used_dir, _)) = &used {
        let used_path = used_dir.join("current.json");
        if holders.len() > 1 {
            l.info(&format!(
                "{} state dirs hold a current.json; open and an unpinned tui use the freshest, {}",
                holders.len(),
                used_path.display()
            ))?;
            for (d, c) in &holders {
                let written = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(c.ts);
                l.line(&format!(
                    "  {}: session {}, written {}",
                    d.join("current.json").display(),
                    c.session_id,
                    age(s.now, written)
                ))?;
            }
        } else if canon(used_dir) != canon(dir) {
            l.info(&format!(
                "no {}; open and an unpinned tui use {} (another candidate state dir)",
                path.display(),
                used_path.display()
            ))?;
        }
    }
    if let Some((_, cur)) = used {
        let written = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(cur.ts);
        let store = match &cur.store {
            Some(p) if p.is_file() => "store exists",
            Some(_) => "store missing",
            None => "no store",
        };
        l.ok(&format!("current.json: session {}, written {}, {store}", cur.session_id, age(s.now, written)))?;
        if let (Some(rec), Some(here)) = (&cur.cursor_dir, cursor) {
            if canon(rec) != canon(here) {
                l.warn(&format!(
                    "current.json was written for cursor dir {r}, not {}; export CTXVIZ_CURSOR_DIR={r}",
                    here.display(),
                    r = rec.display()
                ))?;
            }
        }
        let this = build_info::VERSION;
        match cur.ctxviz_version.as_deref() {
            Some(v) if v == this => {}
            Some(v) => l.warn(&format!(
                "current.json was written by ctxviz {v}, this is {this}: restart agent after reinstalling"
            ))?,
            None => l.warn(&format!(
                "current.json was written by an older ctxviz (no version recorded), this is {this}: \
                 restart agent after reinstalling"
            ))?,
        }
    }
    let stale = stale_tmp_files(dir, s.now);
    if stale > 0 {
        l.info(&format!("{stale} stale temp files in {} (ctxviz tui removes them on start)", dir.display()))?;
    }
    Ok(())
}

/// Regular files named like [`session::is_tmp_name`] and older than
/// [`session::TMP_STALE_AFTER`]. Counts only: doctor removes nothing.
fn stale_tmp_files(dir: &Path, now: SystemTime) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else { return 0 };
    entries
        .flatten()
        .filter(|e| session::is_tmp_name(&e.file_name().to_string_lossy()))
        .filter_map(|e| std::fs::symlink_metadata(e.path()).ok())
        .filter(|m| m.is_file())
        .filter(|m| {
            m.modified().ok().and_then(|t| now.duration_since(t).ok()).is_some_and(|a| a > session::TMP_STALE_AFTER)
        })
        .count()
}

/// Everything the Grok section reads from the process, beyond [`Setup`].
pub struct GrokSetup {
    /// The resolved Grok home and which variable chose it.
    pub home: anyhow::Result<(PathBuf, GrokDirSource)>,
    /// `$PATH`, to resolve a bare status line command.
    pub path: Option<OsString>,
    /// The user's home, for a `~/` status line command.
    pub user_home: Option<PathBuf>,
    /// The variables that pick the Grok home, as seen.
    pub vars: Vec<(&'static str, Option<OsString>)>,
}

impl GrokSetup {
    pub fn from_process() -> GrokSetup {
        GrokSetup {
            home: grok::try_grok_dir_with_source(),
            path: std::env::var_os("PATH"),
            user_home: store::home().ok(),
            vars: [grok::CTXVIZ_GROK_DIR_ENV, grok::GROK_HOME_ENV].map(|k| (k, std::env::var_os(k))).to_vec(),
        }
    }
}

/// What `<grok home>/config.toml` holds. It is untrusted input: only a
/// regular file (a symlink to one is allowed, as dotfile managers use them)
/// of at most [`session::MAX_STATE_BYTES`] is read.
enum GrokConfig {
    Missing,
    NotAFile,
    /// Over the size cap or unreadable.
    Unreadable,
    /// The first line of the parse error.
    Invalid(String),
    Parsed(toml::Table),
}

/// `O_NONBLOCK`, so opening a FIFO does not wait for a writer.
#[cfg(any(target_os = "linux", target_os = "android"))]
const O_NONBLOCK: i32 = 0o4000;
#[cfg(not(any(target_os = "linux", target_os = "android")))]
const O_NONBLOCK: i32 = 0x0004;

fn grok_config(home: &Path) -> GrokConfig {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    let path = home.join("config.toml");
    // Open first and check the handle, so the file read is the file checked.
    let file = match std::fs::OpenOptions::new().read(true).custom_flags(O_NONBLOCK).open(&path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // A dangling symlink exists but does not resolve.
            let exists = std::fs::symlink_metadata(&path).is_ok();
            return if exists { GrokConfig::NotAFile } else { GrokConfig::Missing };
        }
        Err(_) => return GrokConfig::Unreadable,
    };
    let Ok(meta) = file.metadata() else { return GrokConfig::Unreadable };
    if !meta.is_file() {
        return GrokConfig::NotAFile;
    }
    if meta.len() > session::MAX_STATE_BYTES {
        return GrokConfig::Unreadable;
    }
    let mut bytes = Vec::new();
    if file.take(session::MAX_STATE_BYTES + 1).read_to_end(&mut bytes).is_err()
        || bytes.len() as u64 > session::MAX_STATE_BYTES
    {
        return GrokConfig::Unreadable;
    }
    let Ok(text) = String::from_utf8(bytes) else { return GrokConfig::Invalid("not UTF-8".into()) };
    match toml::from_str::<toml::Table>(&text) {
        Ok(t) => GrokConfig::Parsed(t),
        // The message quotes the offending line: keep only its first line.
        Err(e) => GrokConfig::Invalid(e.to_string().lines().next().unwrap_or("parse error").trim().to_string()),
    }
}

/// What `[ui.status_line]` in a parsed `config.toml` runs.
enum GrokLine {
    /// `config.toml` is missing or unusable.
    NoConfig,
    Absent,
    NotATable,
    /// A `type` other than `"command"`: `disabled` (also when unset), `builtin`, ...
    NotCommand(String),
    /// `type` is not a string.
    BadType,
    NoCommand,
    /// A program doctor cannot resolve without a shell (variables, quoting).
    Unresolved(String),
    /// The program is not an existing file, or a bare name not on `PATH`.
    NotFound(String),
    RunsThis,
    /// This binary, without the `statusline` subcommand.
    NoSubcommand(String),
    /// Another file named `ctxviz`.
    OtherCtxviz(PathBuf),
    /// A wrapper script or another program.
    Other(String),
    ExeUnknown(PathBuf),
}

/// The program of a shell command line and the rest, when it can be told
/// without a shell: one plain word, or a single- or double-quoted one with no
/// escapes or variables inside.
fn split_command(cmd: &str) -> Option<(&str, &str)> {
    let t = cmd.trim_start();
    for q in ['\'', '"'] {
        if let Some(r) = t.strip_prefix(q) {
            let end = r.find(q)?;
            let word = &r[..end];
            return (q == '\'' || !word.contains(['\\', '$', '`'])).then_some((word, &r[end + 1..]));
        }
    }
    let end = t.find(char::is_whitespace).unwrap_or(t.len());
    let word = &t[..end];
    let special = ['\\', '$', '`', '\'', '"', '|', ';', '&', '<', '>', '(', ')', '*', '?', '{'];
    (!word.is_empty() && !word.contains(special)).then_some((word, &t[end..]))
}

/// `prog` as a file: `~/` expanded, a bare name looked up on `PATH`.
fn resolve_prog(prog: &str, g: &GrokSetup) -> Option<PathBuf> {
    if let Some(rest) = prog.strip_prefix("~/") {
        return g.user_home.as_ref().map(|h| h.join(rest)).filter(|p| p.is_file());
    }
    if prog.contains('/') {
        return Some(PathBuf::from(prog)).filter(|p| p.is_file());
    }
    std::env::split_paths(g.path.as_deref()?).map(|d| d.join(prog)).find(|p| p.is_absolute() && p.is_file())
}

fn grok_status_line(cfg: &GrokConfig, s: &Setup, g: &GrokSetup) -> GrokLine {
    let GrokConfig::Parsed(t) = cfg else { return GrokLine::NoConfig };
    let Some(sl) = t.get("ui").and_then(|ui| ui.as_table()).and_then(|ui| ui.get("status_line")) else {
        return match t.get("ui") {
            Some(ui) if !ui.is_table() => GrokLine::NotATable,
            _ => GrokLine::Absent,
        };
    };
    let Some(sl) = sl.as_table() else { return GrokLine::NotATable };
    let kind = match sl.get("type") {
        None => "disabled",
        Some(toml::Value::String(k)) => k.as_str(),
        Some(_) => return GrokLine::BadType,
    };
    if kind != "command" {
        return GrokLine::NotCommand(kind.to_string());
    }
    let command = sl.get("command").and_then(|c| c.as_str()).unwrap_or("");
    if command.trim().is_empty() {
        return GrokLine::NoCommand;
    }
    let Some((prog, rest)) = split_command(command) else { return GrokLine::Unresolved(command.to_string()) };
    if prog == "~" || (prog.starts_with('~') && !prog.starts_with("~/")) {
        return GrokLine::Unresolved(command.to_string());
    }
    let Some(path) = resolve_prog(prog, g) else { return GrokLine::NotFound(prog.to_string()) };
    let Some(exe) = s.exe.as_deref() else { return GrokLine::ExeUnknown(path) };
    if canon(&path) == canon(exe) {
        return if rest.split_whitespace().next() == Some("statusline") {
            GrokLine::RunsThis
        } else {
            GrokLine::NoSubcommand(command.to_string())
        };
    }
    if path.file_name().is_some_and(|n| n == "ctxviz") {
        return GrokLine::OtherCtxviz(path);
    }
    GrokLine::Other(command.to_string())
}

/// A config-supplied string for display: quoted (escaping controls) and
/// capped; [`Lines`] sanitizes the whole line on top of this.
fn quoted(s: &str) -> String {
    const MAX: usize = 200;
    if s.chars().count() > MAX {
        format!("{:?}...", s.chars().take(MAX).collect::<String>())
    } else {
        format!("{s:?}")
    }
}

/// A path for display in the Grok section, through [`quoted`]: the shared
/// sanitizer leaves bidi controls, which Debug quoting escapes.
fn quoted_path(p: &Path) -> String {
    quoted(&p.to_string_lossy())
}

/// `s` as a TOML basic string.
fn toml_string(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

/// The Grok section: home, `config.toml` and its `[ui.status_line]`,
/// sessions, and whether `current.json` was written for Grok. Missing pieces
/// are INFO; only a Grok setup that exists but is broken WARNs.
fn grok_report(l: &mut Lines, s: &Setup, g: &GrokSetup) -> std::io::Result<()> {
    for (k, v) in &g.vars {
        let v = v.as_ref().map_or_else(|| "-".into(), |v| v.to_string_lossy().into_owned());
        l.line(&format!("{k}: {v}"))?;
    }
    let home = match &g.home {
        Ok((dir, source)) => {
            l.line(&format!("grok home: {} (from {source})", dir.display()))?;
            Some(dir.as_path())
        }
        Err(e) => {
            l.info(&format!("no grok home: {e:#}"))?;
            None
        }
    };
    if let Some(home) = home.filter(|h| h.is_dir()) {
        grok_config_report(l, s, g, home)?;
        grok_sessions(l, s, home)?;
    } else if let Some(home) = home {
        l.info(&format!("grok home {} does not exist: Grok has not run with this home", home.display()))?;
    }
    grok_current(l, s, home)
}

fn grok_config_report(l: &mut Lines, s: &Setup, g: &GrokSetup, home: &Path) -> std::io::Result<()> {
    let path = home.join("config.toml");
    let p = path.display();
    let cfg = grok_config(home);
    match &cfg {
        GrokConfig::Missing => l.info(&format!("{p} is missing, so no [ui.status_line]"))?,
        GrokConfig::NotAFile => return l.warn(&format!("{p} is not a regular file")),
        GrokConfig::Unreadable => return l.warn(&format!("{p} is unreadable or over 1 MiB")),
        GrokConfig::Invalid(e) => return l.warn(&format!("{p} is not valid TOML: {e}")),
        GrokConfig::Parsed(_) => l.line(&format!("grok config: {p}"))?,
    }
    let sl = "[ui.status_line]";
    let restart = |l: &mut Lines| l.info(&format!("Grok reads {sl} only at startup: restart grok after editing {p}"));
    match grok_status_line(&cfg, s, g) {
        GrokLine::NoConfig | GrokLine::Absent => {
            if matches!(cfg, GrokConfig::Parsed(_)) {
                l.info(&format!("{p} has no {sl}"))?;
            }
            let exe = s.exe.as_deref().map_or_else(|| "ctxviz".into(), |e| e.display().to_string());
            l.line(&format!("  to show ctxviz in Grok, add to {p}:"))?;
            l.line(&format!("  {sl}"))?;
            l.line("  type = \"command\"")?;
            l.line(&format!("  command = {}", toml_string(&format!("{exe} statusline"))))?;
            l.line("  padding = 2")?;
            return Ok(());
        }
        GrokLine::NotATable => l.warn(&format!("{sl} in {p} is not a table"))?,
        GrokLine::BadType => l.warn(&format!("{sl} type in {p} is not a string"))?,
        GrokLine::NotCommand(k) => match k.as_str() {
            "disabled" | "off" | "none" | "hidden" | "builtin" => {
                l.info(&format!("{sl} type in {p} is {}, so Grok does not run ctxviz", quoted(&k)))?
            }
            _ => l.warn(&format!("{sl} type in {p} is {}, expected \"command\"", quoted(&k)))?,
        },
        GrokLine::NoCommand => l.warn(&format!("{sl} command in {p} is empty"))?,
        GrokLine::Unresolved(c) => {
            l.info(&format!("{sl} in {p} runs {}; doctor cannot resolve its program without a shell", quoted(&c)))?
        }
        GrokLine::NotFound(prog) => {
            l.warn(&format!("{sl} command {} in {p} is not an existing file or on PATH", quoted(&prog)))?
        }
        GrokLine::RunsThis => l.ok(&format!("{sl} in {p} runs this binary"))?,
        GrokLine::NoSubcommand(c) => {
            l.warn(&format!("{sl} in {p} runs this binary as {}, without the statusline subcommand", quoted(&c)))?
        }
        GrokLine::OtherCtxviz(path) => {
            let exe = s.exe.as_deref().map(quoted_path).unwrap_or_default();
            l.warn(&format!("{sl} in {p} runs {}, not this binary {exe}", quoted_path(&path)))?
        }
        GrokLine::Other(c) => l.info(&format!(
            "{sl} in {p} runs {}, not this binary directly (a wrapper script or another program)",
            quoted(&c)
        ))?,
        GrokLine::ExeUnknown(path) => {
            l.info(&format!("{sl} in {p} runs {}; this binary's path is unknown", quoted_path(&path)))?
        }
    }
    restart(l)
}

/// The sessions the reader sees: [`super::grok_candidates`] over
/// [`grok::sessions_dir`] (`<grok home>/agent-host/sessions/<id>/` with a
/// `session.sqlite`), and the newest by the time session selection ranks by.
fn grok_sessions(l: &mut Lines, s: &Setup, home: &Path) -> std::io::Result<()> {
    let dir = grok::sessions_dir(home);
    if !dir.is_dir() {
        return l.info(&format!("no grok sessions dir {}: Grok has not saved a session yet", dir.display()));
    }
    let scan = super::grok_candidates(home, None);
    let capped =
        if scan.capped { format!(", first {} sessions examined", super::MAX_SESSION_SCAN) } else { String::new() };
    let summary = format!("grok sessions dir: {} ({} sessions{capped}", dir.display(), scan.total);
    if scan.total == 0 {
        return l.info(&format!("{summary})"));
    }
    match scan.candidates.iter().filter_map(|c| c.time).max() {
        Some(t) => l.ok(&format!("{summary}, newest written {})", age(s.now, t))),
        None => l.ok(&format!("{summary})")),
    }
}

/// Which source `current.json` was last written for.
fn grok_current(l: &mut Lines, s: &Setup, home: Option<&Path>) -> std::io::Result<()> {
    let Some((_, cur)) = used_current(s) else {
        return l.info("current.json names no source yet: the status line has not run with this state dir");
    };
    match cur.source.as_deref() {
        Some("grok") => {
            l.ok("current.json source: grok")?;
            if let (Some(rec), Some(here)) = (&cur.grok_dir, home) {
                if canon(rec) != canon(here) {
                    l.warn(&format!(
                        "current.json was written for grok home {r}, not {}; export CTXVIZ_GROK_DIR={r}",
                        here.display(),
                        r = rec.display()
                    ))?;
                }
            }
            Ok(())
        }
        None => l.info("current.json source: cursor (the status line last ran for the Cursor CLI)"),
        Some(other) => l.info(&format!("current.json source: {}", quoted(other))),
    }
}

/// One-line, control-free rendering of a store-derived value.
fn show(s: &str) -> std::borrow::Cow<'_, str> {
    sanitize_single_line(s)
}

/// The diagnostics for the store at `path`, written to `out`. Every
/// store-derived value is sanitized; `blobEncryptionKey` is reported only as
/// present or absent, never printed.
pub fn report(path: &Path, args: &Args, out: &mut dyn Write) -> anyhow::Result<i32> {
    writeln!(out, "store: {}", show(&path.display().to_string()))?;
    let stamp = crate::store::last_write(path);
    writeln!(out, "wal size: {:?}", stamp.wal_size)?;
    // Cursor-specific diagnostics: they read the raw store (meta, blobs table).
    let store = match SessionStore::open(path)? {
        SessionStore::Cursor(store) => store,
        SessionStore::Grok(store) => return report_grok(&store, out),
    };
    let meta = store.meta()?;
    let mut keys: Vec<_> = meta.raw.keys().map(|k| show(k).into_owned()).collect();
    keys.sort();
    writeln!(out, "meta keys: {}", keys.join(", "))?;
    writeln!(out, "agentId: {}", show(meta.agent_id.as_deref().unwrap_or("-")))?;
    writeln!(out, "name: {}", show(meta.name.as_deref().unwrap_or("-")))?;
    // Presence only: the key itself must never reach the terminal or logs.
    writeln!(out, "blobEncryptionKey present: {}", meta.blob_encryption_key.as_deref().is_some_and(|k| !k.is_empty()))?;
    let n: i64 = store.conn().query_row("select count(*) from blobs", [], |r| r.get(0))?;
    writeln!(out, "blobs: {n} (max rowid {})", store.max_rowid()?)?;

    let mut problems = 0;
    let Some(root_id) = meta.latest_root_blob_id.as_deref() else {
        writeln!(out, "WARN: meta has no latestRootBlobId (new chat?)")?;
        return Ok(1);
    };
    writeln!(out, "latestRootBlobId: {}", show(root_id))?;
    let Some(root) = store.blob(root_id)? else {
        writeln!(out, "WARN: latest root blob is missing from blobs")?;
        return Ok(1);
    };
    let is_root = schema::is_root(&root);
    writeln!(
        out,
        "latest root: {} bytes, structural root test: {}",
        root.len(),
        if is_root { "pass" } else { "FAIL" }
    )?;
    if !is_root {
        problems += 1;
    }
    if !schema::looks_like_json(&root) && pb::decode(&root).is_err() {
        writeln!(out, "WARN: latest root is neither JSON nor decodable protobuf; blobs may be encrypted")?;
        problems += 1;
    }

    // Sample a few message blobs: they should be JSON.
    if let Ok(info) = breakdown::decode_root(&root) {
        writeln!(
            out,
            "message ids: {}, createdAt (field {}): {:?}",
            info.message_ids.len(),
            schema::root::CREATED_AT,
            info.created_at
        )?;
        match &info.details {
            Some(td) => writeln!(
                out,
                "token details: used {} / max {}, {} categories",
                td.used_tokens,
                td.max_tokens,
                td.categories.len()
            )?,
            None => writeln!(out, "WARN: latest root has no token details (field {})", schema::root::TOKEN_DETAILS)?,
        }
        let sample: Vec<_> = info.message_ids.iter().take(5).collect();
        let mut opaque = 0;
        for id in &sample {
            if let Some(b) = store.blob(id)? {
                if !schema::looks_like_json(&b) {
                    opaque += 1;
                }
            }
        }
        if opaque > 0 {
            writeln!(
                out,
                "WARN: {opaque}/{} sampled message blobs are not JSON; blobs may be encrypted",
                sample.len()
            )?;
            problems += 1;
        }
    }

    writeln!(out, "\nroot field tree (number:wire_type, ×count, len, preview):")?;
    dump(out, &root, 1, args.depth, args.repeat)?;
    Ok(if problems > 0 { 1 } else { 0 })
}

/// Short diagnostics for a Grok `session.sqlite`: manifest, blob count, and
/// the latest root's structure and token details.
fn report_grok(store: &grok::GrokStore, out: &mut dyn Write) -> anyhow::Result<i32> {
    let meta = store.meta()?;
    writeln!(out, "source: grok")?;
    writeln!(out, "sessionId: {}", show(meta.agent_id.as_deref().unwrap_or("-")))?;
    writeln!(out, "title: {}", show(meta.name.as_deref().unwrap_or("-")))?;
    writeln!(out, "model: {}", show(meta.last_used_model.as_deref().unwrap_or("-")))?;
    let n: i64 = store.conn().query_row(
        "select count(*) from cursorDiskKV where substr(key, 1, ?1) = ?2",
        rusqlite::params![grok::BLOB_PREFIX.len() as i64, grok::BLOB_PREFIX],
        |r| r.get(0),
    )?;
    writeln!(out, "blobs: {n} (max rowid {})", store.max_rowid()?)?;
    let Some(root_id) = meta.latest_root_blob_id.as_deref().filter(|id| !id.is_empty()) else {
        writeln!(out, "WARN: no session manifest or no latestRootBlobIdHex (new session?)")?;
        return Ok(1);
    };
    writeln!(out, "latestRootBlobIdHex: {}", show(root_id))?;
    let Some(root) = store.blob(root_id)? else {
        writeln!(out, "WARN: latest root blob is missing from cursorDiskKV")?;
        return Ok(1);
    };
    let is_root = schema::is_root(&root);
    writeln!(
        out,
        "latest root: {} bytes, structural root test: {}",
        root.len(),
        if is_root { "pass" } else { "FAIL" }
    )?;
    let info = match breakdown::decode_root(&root) {
        Ok(info) => info,
        Err(e) => {
            writeln!(out, "WARN: latest root does not decode: {}", show(&format!("{e:#}")))?;
            return Ok(1);
        }
    };
    writeln!(out, "message ids: {}, createdAt: {:?}", info.message_ids.len(), info.created_at)?;
    match &info.details {
        Some(td) => {
            writeln!(
                out,
                "token details: used {} / max {}, {} categories",
                td.used_tokens,
                td.max_tokens,
                td.categories.len()
            )?;
            Ok(if is_root { 0 } else { 1 })
        }
        None => {
            writeln!(out, "WARN: latest root has no token details (field {})", schema::root::TOKEN_DETAILS)?;
            Ok(1)
        }
    }
}

fn wt_name(wt: u8) -> &'static str {
    match wt {
        0 => "varint",
        1 => "fixed64",
        2 => "bytes",
        3 => "group",
        5 => "fixed32",
        _ => "?",
    }
}

fn printable(b: &[u8]) -> Option<&str> {
    let s = std::str::from_utf8(b).ok()?;
    (!s.is_empty() && s.chars().all(|c| !c.is_control() || c == '\n' || c == '\t' || c == '\r')).then_some(s)
}

fn preview(b: &[u8]) -> String {
    if let Some(s) = printable(b) {
        let s: String = s.chars().take(60).collect::<String>().replace('\n', "⏎");
        // `{:?}` escapes C0/C1, but not every character a terminal treats as
        // a line break (U+2028/9): sanitize the quoted form too.
        return show(&format!("{s:?}")).into_owned();
    }
    let head = schema::hex(&b[..b.len().min(16)]);
    if b.len() > 16 {
        format!("0x{head}…")
    } else {
        format!("0x{head}")
    }
}

fn dump(out: &mut dyn Write, buf: &[u8], level: usize, max_depth: usize, repeat: usize) -> std::io::Result<()> {
    let pad = "  ".repeat(level);
    let fields = match pb::decode(buf) {
        Ok(f) => f,
        Err(e) => {
            return writeln!(out, "{pad}<undecodable: {}>", show(&e.to_string()));
        }
    };
    // Group runs of the same field number.
    let mut i = 0;
    while i < fields.len() {
        let f = fields[i];
        let mut j = i;
        while j < fields.len() && fields[j].number == f.number {
            j += 1;
        }
        let run = &fields[i..j];
        let count = if run.len() > 1 { format!(" ×{}", run.len()) } else { String::new() };
        for (k, g) in run.iter().enumerate().take(repeat) {
            let tag =
                if k == 0 { format!("{}:{}{}", g.number, wt_name(g.wire_type), count) } else { "  ...".to_string() };
            match g.value {
                pb::Value::Varint(v) => writeln!(out, "{pad}{tag} = {v}")?,
                pb::Value::Fixed64(v) => writeln!(out, "{pad}{tag} = {v} (f64 {})", f64::from_bits(v))?,
                pb::Value::Fixed32(v) => writeln!(out, "{pad}{tag} = {v} (f32 {})", f32::from_bits(v))?,
                pb::Value::Bytes(b) | pb::Value::Group(b) => {
                    writeln!(out, "{pad}{tag} len={} {}", b.len(), preview(b))?;
                    let nested = printable(b).is_none() && !b.is_empty() && pb::decode(b).is_ok();
                    let is_id = level == 1 && g.number == schema::root::MESSAGE_IDS;
                    if nested && level < max_depth && !is_id {
                        dump(out, b, level + 1, max_depth, repeat)?;
                    }
                }
            }
        }
        i = j;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TempDir;

    const SECRET: &str = "SECRET-KEY-6b1f0c9e2d";

    /// The test binary, standing in for the installed ctxviz.
    fn exe() -> PathBuf {
        std::env::current_exe().unwrap()
    }

    fn write_json(path: &Path, v: &serde_json::Value) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, serde_json::to_vec_pretty(v).unwrap()).unwrap();
    }

    fn status_line_config(command: &str) -> serde_json::Value {
        serde_json::json!({ "version": 1, "statusLine": { "type": "command", "command": command, "padding": 2 } })
    }

    fn current(dir: &Path, ts: u64, version: Option<&str>) -> CurrentSession {
        CurrentSession {
            session_id: "sess-1".into(),
            store: Some(dir.join("chats/proj/agent-1/store.db")),
            cursor_dir: Some(dir.to_path_buf()),
            ctxviz_version: version.map(String::from),
            ts,
            ..Default::default()
        }
    }

    /// A setup with nothing to warn about: a cursor dir with one store, a
    /// status line running [`exe`], and a fresh `current.json` from this
    /// version. Returns the cursor dir too.
    fn ok_setup(root: &TempDir) -> (Setup, PathBuf) {
        let dir = root.join("cursor");
        let store = dir.join("chats/proj/agent-1/store.db");
        std::fs::create_dir_all(store.parent().unwrap()).unwrap();
        std::fs::write(&store, b"").unwrap();
        write_json(&dir.join("cli-config.json"), &status_line_config(&format!("{} statusline", exe().display())));
        let state = dir.join("ctxviz");
        std::fs::create_dir_all(&state).unwrap();
        current(&dir, CurrentSession::now_ts(), Some(build_info::VERSION))
            .write_to(&state.join("current.json"))
            .unwrap();
        let setup = Setup {
            cursor: Ok((dir.clone(), CursorDirSource::Home)),
            candidates: vec![(dir.clone(), CursorDirSource::Home)],
            state_dir: Ok(state.clone()),
            state_candidates: vec![state],
            exe: Some(exe()),
            in_kitty: true,
            vars: vec![("CTXVIZ_CURSOR_DIR", None), ("CURSOR_CONFIG_DIR", Some("/x\x1b[2J".into()))],
            now: SystemTime::now(),
        };
        (setup, dir)
    }

    /// The WARN count and the output, which must be clean.
    fn run_setup(s: &Setup) -> (usize, String) {
        let mut out = Vec::new();
        let warns = setup_report(&mut out, s).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(crate::text::is_clean(&text), "{text:?}");
        assert_eq!(warns, text.lines().filter(|l| l.starts_with("WARN: ")).count(), "{text}");
        (warns, text)
    }

    #[test]
    fn setup_all_ok() {
        let root = TempDir::new("doctor-ok");
        let (s, _) = ok_setup(&root);
        let (warns, text) = run_setup(&s);
        assert_eq!(warns, 0, "{text}");
        assert!(text.starts_with(&format!("ctxviz {} ({})\n", build_info::VERSION, build_info::BUILD)), "{text}");
        assert!(text.contains("CTXVIZ_CURSOR_DIR: -\n"), "{text}");
        assert!(text.contains("CURSOR_CONFIG_DIR: /x\u{FFFD}[2J\n"), "{text}");
        assert!(text.contains("(from ~/.cursor)"), "{text}");
        assert!(text.contains("runs this binary"), "{text}");
        assert!(text.contains("(1 projects, 1 stores, newest written"), "{text}");
        assert!(text.contains("OK: current.json: session sess-1, written 0s ago, store exists"), "{text}");
        assert!(text.contains("OK: KITTY_LISTEN_ON set"), "{text}");
        assert!(!text.contains("INFO:"), "{text}");
    }

    #[test]
    fn setup_info_paths_do_not_warn() {
        let root = TempDir::new("doctor-info");
        let (mut s, dir) = ok_setup(&root);
        s.in_kitty = false;
        std::fs::remove_file(dir.join("chats/proj/agent-1/store.db")).unwrap();
        let state = dir.join("ctxviz");
        std::fs::remove_file(state.join("current.json")).unwrap();
        let old = std::fs::File::create(state.join(".current.json.tmp.1.2.0")).unwrap();
        old.set_modified(SystemTime::now() - std::time::Duration::from_secs(7200)).unwrap();
        std::fs::write(state.join(".current.json.tmp.1.3.0"), b"fresh").unwrap();
        let (warns, text) = run_setup(&s);
        assert_eq!(warns, 0, "{text}");
        assert!(text.contains("INFO: not in Kitty (ctxviz open unavailable)"), "{text}");
        assert!(text.contains("INFO: no chat has a checkpoint yet: send one message in agent"), "{text}");
        assert!(text.contains("(1 projects, 0 stores)"), "{text}");
        assert!(text.contains("current.json: the status line has not run with this state dir"), "{text}");
        assert!(text.contains("INFO: 1 stale temp files in"), "{text}");
        assert!(text.contains("ctxviz tui removes them on start"), "{text}");
        // Read-only: the stale file is still there.
        assert!(state.join(".current.json.tmp.1.2.0").exists());
    }

    #[test]
    fn setup_warns_on_cli_config_problems() {
        let root = TempDir::new("doctor-cli-config");
        let (s, dir) = ok_setup(&root);
        let cfg = dir.join("cli-config.json");
        let other = root.join("other-ctxviz");
        std::fs::write(&other, b"").unwrap();
        let other_cfg = status_line_config(&format!("{} statusline", other.display())).to_string();
        let cases: [(Option<&str>, &str); 7] = [
            (None, "the Cursor CLI has not used this dir, or it is the wrong dir"),
            (Some("{not json"), "is not a JSON object"),
            (Some(r#"{"version": 1}"#), "has no statusLine; add:"),
            (Some(r#"{"statusLine": {"type": "text\u001b[31m", "command": "x"}}"#), "expected \"command\""),
            (Some(r#"{"statusLine": {"type": "command", "command": "  "}}"#), "statusLine.command in"),
            (
                Some(r#"{"statusLine": {"type": "command", "command": "/nonexistent/ctxviz x"}}"#),
                "/nonexistent/ctxviz in",
            ),
            (Some(&other_cfg), "not this binary"),
        ];
        for (i, (body, want)) in cases.into_iter().enumerate() {
            match body {
                Some(b) => std::fs::write(&cfg, b).unwrap(),
                None => std::fs::remove_file(&cfg).unwrap(),
            }
            let (warns, text) = run_setup(&s);
            assert_eq!(warns, 1, "case {i}: {text}");
            assert!(text.contains(want), "case {i}: {text}");
            if i == 2 {
                assert!(text.contains(&format!("\"command\": \"{} statusline\",", exe().display())), "{text}");
                assert!(text.contains("\"type\": \"command\""), "{text}");
                assert!(text.contains("\"padding\": 2"), "{text}");
            }
            if i == 6 {
                assert!(text.contains(&other.display().to_string()), "{text}");
                assert!(text.contains(&exe().display().to_string()), "{text}");
            }
        }
    }

    #[test]
    fn setup_warns_about_other_candidates() {
        let root = TempDir::new("doctor-other");
        let (mut s, dir) = ok_setup(&root);
        let other = root.join("other");
        s.candidates.push((other.clone(), CursorDirSource::ConfigDirEnv));
        // Configured only in the other dir.
        write_json(&dir.join("cli-config.json"), &serde_json::json!({ "version": 1 }));
        write_json(&other.join("cli-config.json"), &status_line_config("/bin/sh statusline"));
        let (warns, text) = run_setup(&s);
        assert_eq!(warns, 2, "{text}");
        let want = format!(
            "WARN: statusLine is configured in {}/cli-config.json but not in {}/cli-config.json",
            other.display(),
            dir.display()
        );
        assert!(text.contains(&want), "{text}");
        assert!(text.contains(&format!("other cursor dir: {} (from $CURSOR_CONFIG_DIR)", other.display())), "{text}");

        // A newer current.json in the other dir: the status line runs there.
        write_json(&dir.join("cli-config.json"), &status_line_config(&format!("{} statusline", exe().display())));
        let here = dir.join("ctxviz/current.json");
        current(&dir, CurrentSession::now_ts() - 100, Some(build_info::VERSION)).write_to(&here).unwrap();
        std::fs::create_dir_all(other.join("ctxviz")).unwrap();
        let there = other.join("ctxviz/current.json");
        current(&other, CurrentSession::now_ts(), Some(build_info::VERSION)).write_to(&there).unwrap();
        let (warns, text) = run_setup(&s);
        assert_eq!(warns, 1, "{text}");
        let want = format!(
            "WARN: {o}/ctxviz/current.json is newer than {r}/ctxviz/current.json: \
             if agent runs under {o}, export CTXVIZ_CURSOR_DIR={o}; \
             if it is stale, start agent once under {r} and it will be superseded",
            o = other.display(),
            r = dir.display()
        );
        assert!(text.contains(&want), "{text}");

        // No current.json here at all.
        std::fs::remove_file(&here).unwrap();
        let (warns, text) = run_setup(&s);
        assert_eq!(warns, 1, "{text}");
        let want = format!(
            "WARN: {o}/ctxviz/current.json exists and {r} has none: if agent runs under {o}",
            o = other.display(),
            r = dir.display()
        );
        assert!(text.contains(&want), "{text}");
        current(&dir, CurrentSession::now_ts() - 100, Some(build_info::VERSION)).write_to(&here).unwrap();

        // An older one is fine.
        current(&other, CurrentSession::now_ts() - 1000, Some(build_info::VERSION)).write_to(&there).unwrap();
        assert_eq!(run_setup(&s).0, 0);
    }

    #[test]
    fn setup_warns_on_current_json() {
        let root = TempDir::new("doctor-current");
        let (s, dir) = ok_setup(&root);
        let path = dir.join("ctxviz/current.json");
        let now = CurrentSession::now_ts();

        let elsewhere = root.join("elsewhere");
        current(&elsewhere, now, Some(build_info::VERSION)).write_to(&path).unwrap();
        let (warns, text) = run_setup(&s);
        assert_eq!(warns, 1, "{text}");
        assert!(text.contains(&format!("export CTXVIZ_CURSOR_DIR={}", elsewhere.display())), "{text}");
        assert!(text.contains("store missing"), "{text}");

        for version in [Some("0.0.1"), None] {
            current(&dir, now, version).write_to(&path).unwrap();
            let (warns, text) = run_setup(&s);
            assert_eq!(warns, 1, "{version:?}: {text}");
            assert!(text.contains("restart agent after reinstalling"), "{text}");
        }

        std::fs::write(&path, br#"{"session_id": "../x", "ts": 1}"#).unwrap();
        let (warns, text) = run_setup(&s);
        assert_eq!(warns, 1, "{text}");
        assert!(text.contains("current.json is unreadable or invalid"), "{text}");
    }

    #[test]
    fn setup_reports_current_json_in_several_state_dirs() {
        let root = TempDir::new("doctor-state-candidates");
        let (mut s, dir) = ok_setup(&root);
        let now = CurrentSession::now_ts();
        let here = dir.join("ctxviz");
        let other = root.join("grok/ctxviz");
        let grok = |ts| CurrentSession {
            session_id: "grok-1".into(),
            source: Some("grok".into()),
            ctxviz_version: Some(build_info::VERSION.into()),
            ts,
            ..Default::default()
        };
        s.state_candidates = vec![here.clone(), other.clone(), here.clone()];
        // One holder: nothing extra.
        let (warns, text) = run_setup(&s);
        assert_eq!(warns, 0, "{text}");
        assert!(!text.contains("state dirs hold"), "{text}");

        // A fresher Grok current.json in another candidate is the one used.
        grok(now).write_to(&other.join("current.json")).unwrap();
        current(&dir, now - 100, Some(build_info::VERSION)).write_to(&here.join("current.json")).unwrap();
        let (warns, text) = run_setup(&s);
        assert_eq!(warns, 0, "{text}");
        let want = format!(
            "INFO: 2 state dirs hold a current.json; open and an unpinned tui use the freshest, {}",
            other.join("current.json").display()
        );
        assert!(text.contains(&want), "{text}");
        assert!(
            text.contains(&format!("  {}: session sess-1, written", here.join("current.json").display())),
            "{text}"
        );
        assert!(text.contains("OK: current.json: session grok-1"), "{text}");

        // The resolved dir's file wins when it is the newer one.
        current(&dir, now, Some(build_info::VERSION)).write_to(&here.join("current.json")).unwrap();
        grok(now - 100).write_to(&other.join("current.json")).unwrap();
        let (_, text) = run_setup(&s);
        assert!(text.contains(&format!("use the freshest, {}", here.join("current.json").display())), "{text}");
        assert!(text.contains("OK: current.json: session sess-1"), "{text}");

        // Only the other candidate has one.
        std::fs::remove_file(here.join("current.json")).unwrap();
        let (warns, text) = run_setup(&s);
        assert_eq!(warns, 0, "{text}");
        assert!(text.contains("(another candidate state dir)"), "{text}");
        assert!(text.contains("OK: current.json: session grok-1"), "{text}");
        assert!(!text.contains("has not run with this state dir"), "{text}");

        // An invalid file in another candidate does not count as a holder.
        current(&dir, now, Some(build_info::VERSION)).write_to(&here.join("current.json")).unwrap();
        std::fs::write(other.join("current.json"), br#"{"session_id": "../x", "ts": 1}"#).unwrap();
        let (warns, text) = run_setup(&s);
        assert_eq!(warns, 0, "{text}");
        assert!(!text.contains("state dirs hold"), "{text}");
    }

    #[test]
    fn a_newer_grok_current_json_in_another_cursor_dir_is_no_cursor_warning() {
        let root = TempDir::new("doctor-other-grok");
        let (mut s, _) = ok_setup(&root);
        let other = root.join("xdg/cursor");
        s.candidates.push((other.clone(), CursorDirSource::XdgConfigHome));
        s.state_candidates.push(other.join("ctxviz"));
        let cur = CurrentSession {
            session_id: "grok-1".into(),
            source: Some("grok".into()),
            ctxviz_version: Some(build_info::VERSION.into()),
            ts: CurrentSession::now_ts() + 1,
            ..Default::default()
        };
        cur.write_to(&other.join("ctxviz/current.json")).unwrap();
        let (warns, text) = run_setup(&s);
        assert_eq!(warns, 0, "{text}");
        assert!(!text.contains("export CTXVIZ_CURSOR_DIR"), "{text}");
        assert!(text.contains("2 state dirs hold a current.json"), "{text}");
    }

    #[test]
    fn setup_warns_on_missing_dirs() {
        let root = TempDir::new("doctor-dirs");
        let (mut s, _) = ok_setup(&root);
        let missing = root.join("cur\x1b]52;c;QUJD\x07sor");
        s.cursor = Ok((missing.clone(), CursorDirSource::CtxvizEnv));
        s.candidates = vec![(missing, CursorDirSource::CtxvizEnv)];
        s.state_dir = Ok(root.join("state"));
        s.state_candidates = vec![root.join("state")];
        let (warns, text) = run_setup(&s);
        // Not a directory, no cli-config.json, no chats dir.
        assert_eq!(warns, 3, "{text}");
        assert!(text.contains("is not a directory"), "{text}");
        assert!(text.contains("is missing"), "{text}");
        assert!(text.contains("(from $CTXVIZ_CURSOR_DIR)"), "{text}");

        s.cursor = Err(anyhow::anyhow!("HOME is not set"));
        s.candidates.clear();
        s.state_dir = Err(anyhow::anyhow!("HOME is not set\x1b[2J"));
        s.state_candidates.clear();
        let (warns, text) = run_setup(&s);
        assert_eq!(warns, 2, "{text}");
        assert!(text.contains("WARN: no cursor dir: HOME is not set"), "{text}");
        assert!(text.contains("WARN: no state dir: HOME is not set"), "{text}");
    }

    /// A store.db with only a meta row, in a unique dir removed on drop.
    fn store_with_meta(name: &str, meta: serde_json::Value) -> (TempDir, std::path::PathBuf) {
        let dir = TempDir::new(&format!("doctor-{name}"));
        let path = dir.0.join("store.db");
        let c = rusqlite::Connection::open(&path).unwrap();
        c.execute_batch(
            "create table blobs(id text primary key, data blob); create table meta(key text primary key, value text);",
        )
        .unwrap();
        let hex = schema::hex(&serde_json::to_vec(&meta).unwrap());
        c.execute("insert into meta(key, value) values (?, ?)", rusqlite::params![schema::META_KEY, hex]).unwrap();
        drop(c);
        (dir, path)
    }

    #[test]
    fn never_prints_the_key_and_sanitizes_meta() {
        let (_dir, path) = store_with_meta(
            "key",
            serde_json::json!({
                "agentId": "\u{9b}31magent",
                "name": "\x1b]52;c;QUJD\x07chat",
                "blobEncryptionKey": SECRET,
                "latestRootBlobId": "\x1bP@kitty-cmd{\"cmd\":\"launch\"}\x1b\\",
                "\x1b[2Jkey": 1,
            }),
        );
        let mut out = Vec::new();
        let code = report(&path, &Args::default(), &mut out).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 1, "{text}");
        assert!(!text.contains(SECRET), "{text}");
        assert!(text.contains("blobEncryptionKey present: true"), "{text}");
        assert!(crate::text::is_clean(&text), "{text:?}");
        assert!(text.contains("name: \u{FFFD}]52;c;QUJD\u{FFFD}chat"), "{text}");
    }
}
