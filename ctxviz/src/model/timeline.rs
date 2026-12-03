//! Checkpoint timeline with an incremental rowid cache.
//!
//! Every checkpoint inserts a new root blob and `blobs.rowid` is insertion
//! ordered, so scanning `rowid > last_rowid` yields new checkpoints in
//! chronological order. Roots come in twins (differing only in field 4); they
//! are collapsed on `(message_count, used_tokens)`, keeping the lower rowid.
//! Roots without token details (field 5) are skipped.
//!
//! Grok sessions: the raw root scan above is what is cached, but Grok writes
//! a root per step with the same usage and a growing message list, so the
//! raw series repeats each model call. [`Timeline::view`] turns it into one
//! checkpoint per turn using the `usage.json` and `grok-compactions`
//! sidecars (see [`grok_view`]); views are never used as a cache.
//!
//! The cache lives at `<state dir>/<agentId>.json`, where the state dir is
//! `$CTXVIZ_STATE_DIR` or `<cursor dir>/ctxviz` (see [`session::state_dir`]),
//! with the cursor dir resolved by [`crate::store::try_cursor_dir`].
//! Agent ids come from the store, so ids that are not [`text::valid_id`] map
//! to a hashed name instead (see [`cache_path`]). Deleting the file resets it.

use crate::model::breakdown;
use crate::source::grok::{self, UsageTurn};
use crate::source::{CheckpointRoot, SessionRef};
use crate::store;
use crate::{session, text};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// Bump when the cache layout or the checkpoint derivation changes.
pub const CACHE_VERSION: u32 = 1;

/// Category id whose growth marks a compaction.
pub const SUMMARY_CATEGORY: &str = "summarized_conversation";

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Checkpoint {
    pub rowid: i64,
    pub root_id: String,
    pub message_count: usize,
    pub used_tokens: u64,
    pub max_tokens: u64,
    /// (category id, tokens) in server order.
    pub categories: Vec<(String, u64)>,
    pub compaction: bool,
    /// Turn number (Grok `usage.json`), when the turn is known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn: Option<u64>,
    /// When the turn ended, in milliseconds since the epoch (Grok).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at_ms: Option<u64>,
}

impl Checkpoint {
    /// Twin key: twins share message count and used tokens.
    pub fn key(&self) -> (usize, u64) {
        (self.message_count, self.used_tokens)
    }

    pub fn category(&self, id: &str) -> u64 {
        self.categories.iter().find(|(c, _)| c == id).map_or(0, |(_, t)| *t)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Timeline {
    pub version: u32,
    pub store_path: Option<String>,
    /// Root field 26; cache is invalid if it differs.
    pub store_created_at: Option<u64>,
    pub last_rowid: i64,
    pub checkpoints: Vec<Checkpoint>,
    pub last_notified_band: Option<u8>,
    /// Set on a [`Timeline::view`] that differs from the raw scan; such a
    /// timeline is never accepted as a cache.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub derived: bool,
}

/// State dir for caches; the same dir as [`session::state_dir`].
pub fn state_dir() -> PathBuf {
    session::state_dir()
}

/// `<state dir>/<agentId>.json` for a [`text::valid_id`] id. Any other id (one
/// with `/`, `..`, a leading dot, ...) maps to `<state dir>/invalid-<md5>.json`,
/// so a crafted `meta.agentId` can never place the cache outside the state dir.
pub fn cache_path(agent_id: &str) -> PathBuf {
    if text::valid_id(agent_id) {
        state_dir().join(format!("{agent_id}.json"))
    } else {
        state_dir().join(format!("invalid-{:x}.json", md5::compute(agent_id.as_bytes())))
    }
}

fn store_path_string(session: SessionRef<'_>) -> String {
    store::abspath(session.path()).to_string_lossy().into_owned()
}

/// The first roots of a chat carry a field 5 with zero usage (no server
/// count yet); treat them like roots without token details.
fn has_usage(td: &breakdown::TokenDetails) -> bool {
    td.used_tokens > 0
}

/// Twin key of a decoded root, if it has token details with usage.
fn root_key(info: &breakdown::RootInfo) -> Option<(usize, u64)> {
    let td = info.details.as_ref().filter(|td| has_usage(td))?;
    Some((info.message_ids.len(), td.used_tokens))
}

impl Timeline {
    /// Empty timeline bound to `store`, ready for a scan from rowid 0.
    pub fn new<'a>(store: impl Into<SessionRef<'a>>) -> Timeline {
        Timeline { version: CACHE_VERSION, store_path: Some(store_path_string(store.into())), ..Timeline::default() }
    }

    /// Full scan from rowid 0, no cache.
    pub fn scan<'a>(store: impl Into<SessionRef<'a>>) -> Result<Timeline> {
        let store = store.into();
        let mut t = Timeline::new(store);
        t.extend(store)?;
        Ok(t)
    }

    /// Load the cache for `agent_id` (see [`cache_path`]), extend it from new
    /// rowids (or rescan when stale), and save it back when it changed. An
    /// empty `agent_id` scans without a cache; an id that is not
    /// [`text::valid_id`] uses the hashed name from [`cache_path`].
    pub fn load_or_scan<'a>(store: impl Into<SessionRef<'a>>, agent_id: &str) -> Result<Timeline> {
        let store = store.into();
        if agent_id.is_empty() {
            return Timeline::scan(store);
        }
        Timeline::load_or_scan_at(store, &cache_path(agent_id))
    }

    /// [`load_or_scan`](Self::load_or_scan) with an explicit cache file.
    /// Saving is best effort: a read-only state dir never fails the load.
    pub fn load_or_scan_at<'a>(store: impl Into<SessionRef<'a>>, path: &Path) -> Result<Timeline> {
        let store = store.into();
        let cached = Timeline::load(path);
        let (mut t, from_cache) = match &cached {
            Some(c) if c.is_valid_for(store)? => (c.clone(), true),
            _ => (Timeline::new(store), false),
        };
        t.extend(store)?;
        if from_cache && !t.has_latest_root(store)? {
            t = Timeline::scan(store)?;
        }
        if cached.as_ref() != Some(&t) {
            let _ = t.save(path);
        }
        Ok(t)
    }

    /// Read a cache file; `None` when missing, unparsable, or larger than
    /// [`session::MAX_STATE_BYTES`].
    pub fn load(path: &Path) -> Option<Timeline> {
        serde_json::from_slice(&session::read_capped(path)?).ok()
    }

    /// Write the cache atomically (temp file, rename).
    pub fn save(&self, path: &Path) -> Result<()> {
        let res = session::write_atomic(path, &serde_json::to_vec(self)?);
        if path.starts_with(store::NO_HOME) {
            // Keep the internal sentinel path out of the message.
            return res.context("saving timeline cache");
        }
        res.with_context(|| format!("saving timeline cache {}", path.display()))
    }

    /// Version, store path, createdAt and rowid range all agree with `store`.
    fn is_valid_for(&self, store: SessionRef<'_>) -> Result<bool> {
        if self.derived
            || self.version != CACHE_VERSION
            || self.store_path.as_deref() != Some(&store_path_string(store))
        {
            return Ok(false);
        }
        if self.last_rowid > store.max_pos()? {
            return Ok(false);
        }
        let latest = match store.latest_root_id()? {
            Some(id) => store.root_created_at(&id)?,
            None => None,
        };
        Ok(match latest {
            Some(c) => self.store_created_at == Some(c),
            // No latest root yet: nothing to contradict the cache.
            None => true,
        })
    }

    /// The store's latestRootBlobId is a checkpoint, or the twin of one, or
    /// carries no token details (so it never becomes a checkpoint). A missing
    /// root blob (meta updated before the root insert landed) also passes.
    fn has_latest_root(&self, store: SessionRef<'_>) -> Result<bool> {
        let Some(id) = store.latest_root_id()? else { return Ok(true) };
        if self.checkpoints.iter().any(|c| c.root_id == id) {
            return Ok(true);
        }
        let Some(info) = store.checkpoint_root(&id)? else { return Ok(true) };
        Ok(match root_key(&info) {
            Some(key) => self.checkpoints.iter().any(|c| c.key() == key),
            None => true,
        })
    }

    /// Append checkpoints from rows with rowid > last_rowid; returns how many.
    pub fn extend<'a>(&mut self, store: impl Into<SessionRef<'a>>) -> Result<usize> {
        let store = store.into();
        let mut seen: HashSet<(usize, u64)> = self.checkpoints.iter().map(Checkpoint::key).collect();
        let before = self.checkpoints.len();
        store.for_each_checkpoint(self.last_rowid, |pos, root| {
            self.last_rowid = self.last_rowid.max(pos);
            if let Some(root) = root {
                self.push_root(pos, root, &mut seen);
            }
            Ok(())
        })?;
        Ok(self.checkpoints.len() - before)
    }

    /// Append `root` (at `pos`) as a checkpoint if it is new and has usage.
    fn push_root(&mut self, pos: i64, root: CheckpointRoot, seen: &mut HashSet<(usize, u64)>) {
        let CheckpointRoot { id, info } = root;
        if self.store_created_at.is_none() {
            self.store_created_at = info.created_at;
        }
        let Some(td) = info.details.filter(has_usage) else { return };
        let key = (info.message_ids.len(), td.used_tokens);
        if !seen.insert(key) {
            return;
        }
        let categories: Vec<(String, u64)> = td.categories.into_iter().map(|c| (c.id, c.estimated_tokens)).collect();
        let mut cp = Checkpoint {
            rowid: pos,
            root_id: id,
            message_count: key.0,
            used_tokens: td.used_tokens,
            max_tokens: td.max_tokens,
            categories,
            compaction: false,
            turn: None,
            ended_at_ms: None,
        };
        if let Some(prev) = self.checkpoints.last() {
            cp.compaction = cp.category(SUMMARY_CATEGORY) > prev.category(SUMMARY_CATEGORY)
                || (cp.used_tokens < prev.used_tokens && cp.message_count > prev.message_count);
        }
        self.checkpoints.push(cp);
    }

    /// Change in used tokens from each checkpoint to the next, aligned with
    /// `checkpoints[1..]` (empty for fewer than two checkpoints).
    pub fn deltas(&self) -> Vec<i64> {
        self.checkpoints.windows(2).map(|w| w[1].used_tokens as i64 - w[0].used_tokens as i64).collect()
    }

    /// Cheap per-turn proxy: each checkpoint after the first with its delta.
    pub fn per_turn(&self) -> Vec<(&Checkpoint, i64)> {
        self.checkpoints.iter().skip(1).zip(self.deltas()).collect()
    }

    pub fn compactions(&self) -> Vec<&Checkpoint> {
        self.checkpoints.iter().filter(|c| c.compaction).collect()
    }

    pub fn last_delta(&self) -> Option<i64> {
        match self.checkpoints.as_slice() {
            [.., a, b] => Some(b.used_tokens as i64 - a.used_tokens as i64),
            _ => None,
        }
    }

    /// Used tokens of the last `n` checkpoints, oldest first (sparkline input).
    pub fn recent_used(&self, n: usize) -> Vec<u64> {
        let start = self.checkpoints.len().saturating_sub(n);
        self.checkpoints[start..].iter().map(|c| c.used_tokens).collect()
    }
}

impl Timeline {
    /// The timeline as shown: the raw scan for Cursor; for Grok, one
    /// checkpoint per turn from [`grok_view`] with the session dir's sidecars.
    /// Never fails: missing or bad sidecars degrade the view.
    pub fn view<'a>(self, session: impl Into<SessionRef<'a>>) -> Timeline {
        match session.into() {
            SessionRef::Grok(s) => {
                let dir = s.path.parent();
                let turns = dir.and_then(grok::read_usage_turns);
                let compactions = dir.and_then(grok::read_compactions).unwrap_or_default();
                grok_view(self, turns.as_deref(), &compactions)
            }
            SessionRef::Cursor(_) => self,
        }
    }
}

/// Collapse Grok's raw root series into one checkpoint per model call: a run
/// of roots with the same used tokens and a message count that does not drop
/// becomes its last root. A drop in message count starts a compaction
/// segment (Grok's `/compact` replaces the history, usage stays).
fn grok_segments(raw: &[Checkpoint]) -> Vec<Checkpoint> {
    let mut segs: Vec<Checkpoint> = Vec::new();
    for cp in raw {
        let prev = segs.last();
        let dropped = prev.is_some_and(|p| cp.message_count < p.message_count);
        match segs.last_mut() {
            Some(last) if !dropped && cp.used_tokens == last.used_tokens => {
                *last = Checkpoint { compaction: last.compaction, ..cp.clone() };
            }
            _ => segs.push(Checkpoint { compaction: dropped, ..cp.clone() }),
        }
    }
    segs
}

/// Match `turns` to `segs`: a compaction turn (id in `compactions`) takes
/// one compaction segment, another turn takes one segment per model call
/// and none of them may be a compaction; turns without calls that are not
/// compactions are skipped. Segments past the last turn (a turn still
/// running) are kept as they are. `None` when the two do not line up.
fn align_turns(segs: &[Checkpoint], turns: &[UsageTurn], compactions: &HashSet<String>) -> Option<Vec<Checkpoint>> {
    let mut out = Vec::with_capacity(turns.len());
    let mut i = 0usize;
    for t in turns {
        let is_compaction = t.id.as_ref().is_some_and(|id| compactions.contains(id));
        let take = if is_compaction { 1 } else { usize::try_from(t.model_calls).ok()? };
        if take == 0 {
            continue;
        }
        let run = segs.get(i..i.checked_add(take)?)?;
        if run.iter().any(|s| s.compaction != is_compaction) {
            return None;
        }
        let last = run.last()?;
        out.push(Checkpoint {
            compaction: is_compaction,
            turn: Some(t.number),
            ended_at_ms: t.ended_at_ms,
            ..last.clone()
        });
        i += take;
    }
    out.extend_from_slice(&segs[i..]);
    Some(out)
}

/// Build checkpoints from `usage.json` alone, for when no root carries
/// usage. A one-call turn's input plus output is its context size; for a
/// turn with more calls the per-call mean is an estimate. A compaction turn
/// keeps the previous size. No categories, no max.
fn turns_only(turns: &[UsageTurn], compactions: &HashSet<String>) -> Vec<Checkpoint> {
    let mut out: Vec<Checkpoint> = Vec::new();
    for t in turns {
        let is_compaction = t.id.as_ref().is_some_and(|id| compactions.contains(id));
        let used = match t.model_calls {
            0 if is_compaction => out.last().map_or(0, |c| c.used_tokens),
            0 => continue,
            n => t.input_tokens.saturating_add(t.output_tokens) / n,
        };
        out.push(Checkpoint {
            rowid: i64::try_from(t.number).unwrap_or(i64::MAX),
            used_tokens: used,
            compaction: is_compaction,
            turn: Some(t.number),
            ended_at_ms: t.ended_at_ms,
            ..Checkpoint::default()
        });
    }
    out
}

/// The Grok view of a raw timeline. Roots give the sizes and categories
/// when they line up with `usage.json`; then each checkpoint is a turn, in
/// turn order, with its end time, and compaction turns are flagged. When
/// they do not line up (or `usage.json` is missing or malformed), the
/// collapsed root series is shown with compactions from message-count drops.
/// With no root usage at all, `usage.json` alone is used.
pub fn grok_view(raw: Timeline, turns: Option<&[UsageTurn]>, compactions: &HashSet<String>) -> Timeline {
    let segs = grok_segments(&raw.checkpoints);
    let checkpoints = match turns {
        Some(turns) if segs.is_empty() => turns_only(turns, compactions),
        Some(turns) => align_turns(&segs, turns, compactions).unwrap_or(segs),
        None => segs,
    };
    let derived = checkpoints != raw.checkpoints;
    Timeline { checkpoints, derived, ..raw }
}
