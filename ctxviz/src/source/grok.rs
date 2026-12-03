//! Grok Build TUI backend. Only the home dir resolution exists so far; the
//! session reader plugs in once a real session store has been captured.

use anyhow::{bail, Result};
use std::ffi::OsString;
use std::path::PathBuf;

/// ctxviz's own override for the Grok home, for when the shell's `GROK_HOME`
/// is not the one the TUI uses.
pub const CTXVIZ_GROK_DIR_ENV: &str = "CTXVIZ_GROK_DIR";

/// The Grok TUI's own home override.
pub const GROK_HOME_ENV: &str = "GROK_HOME";

/// Where the Grok home came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GrokDirSource {
    /// `$CTXVIZ_GROK_DIR`.
    CtxvizEnv,
    /// `$GROK_HOME`.
    GrokHomeEnv,
    /// `~/.grok`.
    Home,
}

impl std::fmt::Display for GrokDirSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            GrokDirSource::CtxvizEnv => "$CTXVIZ_GROK_DIR",
            GrokDirSource::GrokHomeEnv => "$GROK_HOME",
            GrokDirSource::Home => "~/.grok",
        })
    }
}

/// A variable's value as a path, or `None` when unset, empty, or only whitespace.
fn set_path(v: Option<OsString>) -> Option<PathBuf> {
    v.filter(|v| !v.to_string_lossy().trim().is_empty()).map(PathBuf::from)
}

/// The Grok home: `$CTXVIZ_GROK_DIR`, else `$GROK_HOME`, else `~/.grok`. A
/// value that is empty or only whitespace counts as unset; a relative path is
/// an error (the status line runs in the workspace, so it would resolve
/// somewhere else). Same rules as [`crate::store::resolve_cursor_dir`].
pub fn resolve_grok_dir(
    ctxviz_env: Option<OsString>,
    grok_home: Option<OsString>,
    home: impl FnOnce() -> Result<PathBuf>,
) -> Result<(PathBuf, GrokDirSource)> {
    let (dir, source) = match (set_path(ctxviz_env), set_path(grok_home)) {
        (Some(d), _) => (d, GrokDirSource::CtxvizEnv),
        (None, Some(d)) => (d, GrokDirSource::GrokHomeEnv),
        (None, None) => (home()?.join(".grok"), GrokDirSource::Home),
    };
    if !dir.is_absolute() {
        bail!("{source} is not an absolute path: {}", dir.display());
    }
    Ok((dir, source))
}

/// [`resolve_grok_dir`] from the process environment.
pub fn try_grok_dir_with_source() -> Result<(PathBuf, GrokDirSource)> {
    resolve_grok_dir(std::env::var_os(CTXVIZ_GROK_DIR_ENV), std::env::var_os(GROK_HOME_ENV), crate::store::home)
}

/// [`try_grok_dir_with_source`] without the source.
pub fn try_grok_dir() -> Result<PathBuf> {
    Ok(try_grok_dir_with_source()?.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resolve(ctxviz: Option<&str>, grok: Option<&str>) -> Result<(PathBuf, GrokDirSource)> {
        resolve_grok_dir(ctxviz.map(OsString::from), grok.map(OsString::from), || Ok(PathBuf::from("/home/u")))
    }

    #[test]
    fn grok_dir_precedence_and_blanks() {
        let ok = |c, g| resolve(c, g).unwrap();
        assert_eq!(ok(None, None), (PathBuf::from("/home/u/.grok"), GrokDirSource::Home));
        assert_eq!(ok(None, Some("/gh")), (PathBuf::from("/gh"), GrokDirSource::GrokHomeEnv));
        assert_eq!(ok(Some("/ctx"), Some("/gh")), (PathBuf::from("/ctx"), GrokDirSource::CtxvizEnv));
        // Blank values count as unset.
        assert_eq!(ok(Some(" \t"), Some("/gh")).1, GrokDirSource::GrokHomeEnv);
        assert_eq!(ok(Some(""), Some("  ")).1, GrokDirSource::Home);
        assert_eq!(GrokDirSource::CtxvizEnv.to_string(), "$CTXVIZ_GROK_DIR");
        assert_eq!(GrokDirSource::GrokHomeEnv.to_string(), "$GROK_HOME");
        assert_eq!(GrokDirSource::Home.to_string(), "~/.grok");
    }

    #[test]
    fn grok_dir_relative_is_an_error() {
        let err = resolve(Some("rel/dir"), None).unwrap_err().to_string();
        assert!(err.contains("$CTXVIZ_GROK_DIR") && err.contains("not an absolute path"), "{err}");
        let err = resolve(None, Some("grok")).unwrap_err().to_string();
        assert!(err.contains("$GROK_HOME"), "{err}");
        // A relative override is not skipped in favor of the next one.
        assert!(resolve(Some("rel"), Some("/gh")).is_err());
    }

    #[test]
    fn grok_dir_without_home_is_an_error() {
        assert!(resolve_grok_dir(None, None, || anyhow::bail!("HOME is not set")).is_err());
        let (d, s) = resolve_grok_dir(None, Some("/gh".into()), || anyhow::bail!("unused")).unwrap();
        assert_eq!((d, s), (PathBuf::from("/gh"), GrokDirSource::GrokHomeEnv));
    }
}
