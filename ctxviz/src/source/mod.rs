//! Session sources: one chat session, whichever agent CLI wrote it.
//!
//! Backends are dispatched with plain enums, not trait objects: Cursor
//! ([`cursor`], over [`crate::store::Store`]) and Grok ([`grok`], over
//! [`grok::GrokStore`]). Adding a backend means a new [`SourceKind`] variant,
//! a new variant on [`SessionStore`] and [`SessionRef`], and one match arm per
//! method below.
//!
//! The model layer ([`crate::model`]) takes a [`SessionRef`], a cheap `Copy`
//! borrowed view. Both `&Store` and `&SessionStore` convert into it, so
//! callers that hold a concrete Cursor store keep working unchanged.

pub mod cursor;
pub mod grok;

use crate::model::breakdown::{RootInfo, TokenDetails};
use crate::store::{MetaRow, Store, WriteStamp};
use anyhow::Result;
use grok::GrokStore;
use std::path::Path;

/// Which agent CLI wrote a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SourceKind {
    Cursor,
    Grok,
}

impl SourceKind {
    /// Lowercase name, as used in flags and state files.
    pub fn as_str(self) -> &'static str {
        match self {
            SourceKind::Cursor => "cursor",
            SourceKind::Grok => "grok",
        }
    }
}

impl std::fmt::Display for SourceKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// An open session store, owned.
pub enum SessionStore {
    Cursor(Store),
    Grok(GrokStore),
}

impl SessionStore {
    /// Open the session store at `path`. The single open point for commands
    /// and the TUI: a file named `session.sqlite` is a Grok session, anything
    /// else a Cursor `store.db`, unless it only opens as a Grok session (a
    /// renamed copy), in which case it is one.
    pub fn open(path: impl AsRef<Path>) -> Result<SessionStore> {
        let path = path.as_ref();
        if grok::is_session_db(path) {
            return SessionStore::open_grok(path);
        }
        SessionStore::open_cursor(path)
            .or_else(|e| SessionStore::open_grok(path).map_err(|_| e.context("not a Grok session store either")))
    }

    /// Open a Grok `session.sqlite` (see [`GrokStore::open`]).
    pub fn open_grok(path: impl AsRef<Path>) -> Result<SessionStore> {
        Ok(SessionStore::Grok(GrokStore::open(path)?))
    }

    /// Open a Cursor `store.db` (see [`Store::open`]).
    pub fn open_cursor(path: impl AsRef<Path>) -> Result<SessionStore> {
        Ok(SessionStore::Cursor(Store::open(path)?))
    }

    /// Borrowed view for the model layer.
    pub fn session(&self) -> SessionRef<'_> {
        self.into()
    }

    pub fn kind(&self) -> SourceKind {
        self.session().kind()
    }

    pub fn path(&self) -> &Path {
        match self {
            SessionStore::Cursor(s) => &s.path,
            SessionStore::Grok(s) => &s.path,
        }
    }

    pub fn write_stamp(&self) -> WriteStamp {
        self.session().write_stamp()
    }
}

impl From<Store> for SessionStore {
    fn from(store: Store) -> SessionStore {
        SessionStore::Cursor(store)
    }
}

/// A borrowed view of one session store; what the model layer reads through.
#[derive(Clone, Copy)]
pub enum SessionRef<'a> {
    Cursor(&'a Store),
    Grok(&'a GrokStore),
}

impl<'a> From<&'a GrokStore> for SessionRef<'a> {
    fn from(store: &'a GrokStore) -> SessionRef<'a> {
        SessionRef::Grok(store)
    }
}

impl<'a> From<&'a Store> for SessionRef<'a> {
    fn from(store: &'a Store) -> SessionRef<'a> {
        SessionRef::Cursor(store)
    }
}

impl<'a> From<&'a SessionStore> for SessionRef<'a> {
    fn from(store: &'a SessionStore) -> SessionRef<'a> {
        match store {
            SessionStore::Cursor(s) => SessionRef::Cursor(s),
            SessionStore::Grok(s) => SessionRef::Grok(s),
        }
    }
}

/// Display-level identity of a session. Strings are raw (not sanitized).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionInfo {
    pub id: Option<String>,
    pub name: Option<String>,
    pub model: Option<String>,
    /// Root field 26 for Cursor.
    pub created_at: Option<u64>,
}

/// The session's latest state: its metadata and decoded latest root.
#[derive(Debug, Clone, Default)]
pub struct SessionHead {
    /// Cursor's `meta` row. Non-Cursor backends fill only `agent_id`, `name`,
    /// and `last_used_model`; every other field stays `None`.
    pub meta: MetaRow,
    pub root: RootInfo,
}

impl SessionHead {
    pub fn info(&self) -> SessionInfo {
        SessionInfo {
            id: self.meta.agent_id.clone(),
            name: self.meta.name.clone(),
            model: self.meta.last_used_model.clone(),
            created_at: self.root.created_at,
        }
    }
}

/// A checkpoint record, already decoded by the backend.
#[derive(Debug, Clone)]
pub struct CheckpointRoot {
    /// Record id (the root blob id for Cursor).
    pub id: String,
    pub info: RootInfo,
}

/// Outcome of the fast token-details read (no tree, no timeline).
#[derive(Debug)]
pub enum DetailsLookup {
    Found(TokenDetails),
    /// No checkpoint yet, or the latest one carries no token details.
    Missing,
    /// The latest checkpoint exists but could not be decoded.
    Undecodable(anyhow::Error),
}

impl<'a> SessionRef<'a> {
    pub fn kind(self) -> SourceKind {
        match self {
            SessionRef::Cursor(_) => SourceKind::Cursor,
            SessionRef::Grok(_) => SourceKind::Grok,
        }
    }

    pub fn path(self) -> &'a Path {
        match self {
            SessionRef::Cursor(s) => &s.path,
            SessionRef::Grok(s) => &s.path,
        }
    }

    /// Change-detection stamp for `watch` and the TUI follower.
    pub fn write_stamp(self) -> WriteStamp {
        match self {
            SessionRef::Cursor(s) => crate::store::last_write(&s.path),
            SessionRef::Grok(s) => crate::store::last_write(&s.path),
        }
    }

    /// Metadata plus the decoded latest root; `Ok(None)` when the session has
    /// no checkpoint yet (or the root write has not landed).
    pub fn head(self) -> Result<Option<SessionHead>> {
        match self {
            SessionRef::Cursor(s) => cursor::head(s),
            SessionRef::Grok(s) => grok::head(s),
        }
    }

    /// Fast path: token details of the latest checkpoint only.
    pub fn token_details(self) -> Result<DetailsLookup> {
        match self {
            SessionRef::Cursor(s) => cursor::token_details(s),
            SessionRef::Grok(s) => grok::token_details(s),
        }
    }

    /// Raw message by id, for the explorer tree. `Ok(None)` when absent.
    ///
    /// Contract: the bytes are a JSON object in Cursor's message shape,
    /// `{"role": ..., "content": ...}` (content a string or a list of parts),
    /// which [`crate::model::tree::build_tree_in`] parses. Non-Cursor backends
    /// re-encode their messages into that shape. Bytes that are not valid JSON
    /// are skipped by the tree, not treated as an error.
    pub fn message(self, id: &str) -> Result<Option<Vec<u8>>> {
        match self {
            SessionRef::Cursor(s) => s.blob(id),
            SessionRef::Grok(s) => s.blob(id),
        }
    }

    // ----------------------------------------------------------------------
    // Checkpoint scanning for the timeline. Positions are backend-defined,
    // strictly increasing in write order, and start above 0 (both backends:
    // the SQLite rowid of the blob row).

    /// Id of the latest checkpoint (cheap change probe).
    pub fn latest_root_id(self) -> Result<Option<String>> {
        match self {
            SessionRef::Cursor(s) => s.latest_root_id(),
            SessionRef::Grok(s) => s.latest_root_id(),
        }
    }

    /// Checkpoint `id`, decoded. `Ok(None)` when the record is missing or is
    /// not a decodable checkpoint.
    pub fn checkpoint_root(self, id: &str) -> Result<Option<RootInfo>> {
        match self {
            SessionRef::Cursor(s) => cursor::checkpoint_root(s, id),
            SessionRef::Grok(s) => grok::checkpoint_root(s, id),
        }
    }

    /// Session creation time recorded in checkpoint `id`, without a full
    /// decode (cache validation probe). `Ok(None)` when missing or absent.
    pub fn root_created_at(self, id: &str) -> Result<Option<u64>> {
        match self {
            SessionRef::Cursor(s) => cursor::root_created_at(s, id),
            SessionRef::Grok(s) => grok::root_created_at(s, id),
        }
    }

    /// Highest record position written so far.
    pub fn max_pos(self) -> Result<i64> {
        match self {
            SessionRef::Cursor(s) => s.max_rowid(),
            SessionRef::Grok(s) => s.max_rowid(),
        }
    }

    /// Visit every record with position > `after_pos` in write order. `f`
    /// gets the position and, for checkpoint records that decode, the decoded
    /// root; other records pass `None` so the caller can still advance.
    pub fn for_each_checkpoint(
        self,
        after_pos: i64,
        f: impl FnMut(i64, Option<CheckpointRoot>) -> Result<()>,
    ) -> Result<()> {
        match self {
            SessionRef::Cursor(s) => cursor::for_each_checkpoint(s, after_pos, f),
            SessionRef::Grok(s) => grok::for_each_checkpoint(s, after_pos, f),
        }
    }
}
