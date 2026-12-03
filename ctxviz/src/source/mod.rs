//! Session sources: one chat session, whichever agent CLI wrote it.
//!
//! Backends are dispatched with plain enums, not trait objects. Only the
//! Cursor backend exists today ([`cursor`], over [`crate::store::Store`]).
//! Adding a backend means a new [`SourceKind`] variant (already reserved for
//! Grok), a new variant on [`SessionStore`] and [`SessionRef`], and one match
//! arm per method below.
//!
//! The model layer ([`crate::model`]) takes a [`SessionRef`], a cheap `Copy`
//! borrowed view. Both `&Store` and `&SessionStore` convert into it, so
//! callers that hold a concrete Cursor store keep working unchanged.

pub mod cursor;

use crate::model::breakdown::{RootInfo, TokenDetails};
use crate::store::{BlobRow, MetaRow, Store, WriteStamp};
use anyhow::Result;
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
}

impl SessionStore {
    /// Open the session store at `path`. The single open point for commands
    /// and the TUI; every store is a Cursor `store.db` today.
    pub fn open(path: impl AsRef<Path>) -> Result<SessionStore> {
        SessionStore::open_cursor(path)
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
        }
    }

    pub fn path(self) -> &'a Path {
        match self {
            SessionRef::Cursor(s) => &s.path,
        }
    }

    /// Change-detection stamp for `watch` and the TUI follower.
    pub fn write_stamp(self) -> WriteStamp {
        match self {
            SessionRef::Cursor(s) => crate::store::last_write(&s.path),
        }
    }

    /// Metadata plus the decoded latest root; `Ok(None)` when the session has
    /// no checkpoint yet (or the root write has not landed).
    pub fn head(self) -> Result<Option<SessionHead>> {
        match self {
            SessionRef::Cursor(s) => cursor::head(s),
        }
    }

    /// Fast path: token details of the latest checkpoint only.
    pub fn token_details(self) -> Result<DetailsLookup> {
        match self {
            SessionRef::Cursor(s) => cursor::token_details(s),
        }
    }

    /// Raw message by id, for the explorer tree.
    pub fn message(self, id: &str) -> Result<Option<Vec<u8>>> {
        match self {
            SessionRef::Cursor(s) => s.blob(id),
        }
    }

    // ----------------------------------------------------------------------
    // Checkpoint scanning for the timeline.

    /// Id of the latest checkpoint (cheap change probe).
    pub fn latest_root_id(self) -> Result<Option<String>> {
        match self {
            SessionRef::Cursor(s) => s.latest_root_id(),
        }
    }

    /// Raw checkpoint (root) data by id.
    pub fn root_blob(self, id: &str) -> Result<Option<Vec<u8>>> {
        match self {
            SessionRef::Cursor(s) => s.blob(id),
        }
    }

    /// Highest record position written so far.
    pub fn max_rowid(self) -> Result<i64> {
        match self {
            SessionRef::Cursor(s) => s.max_rowid(),
        }
    }

    /// Stream records after `after_rowid` in write order.
    pub fn for_each_row(self, after_rowid: i64, f: impl FnMut(BlobRow) -> Result<()>) -> Result<()> {
        match self {
            SessionRef::Cursor(s) => s.for_each_row(after_rowid, f),
        }
    }
}
