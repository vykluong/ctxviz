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
//! Matching turns to roots: roots carry no turn id and no time of their own
//! (field 26 is the session's creation time), so turns and model-call
//! segments can only be matched by count, checked against the token totals
//! each turn records (see [`align_turns`]). A captured session that was
//! compacted and resumed showed what `usage.json` holds: entries in file
//! order, one per turn, numbered on from before the resume (1, 2, 3, then 4),
//! each with a stable `turnId` and an `endedAt` that only grows; a
//! compaction is an entry with zero calls whose id is in `grok-compactions`.
//! Turns are ordered by end time (file order otherwise), never by number,
//! and a match is accepted only when it is exact (see [`align_turns`]).
//! Model calls after the last recorded turn (a turn still running) become
//! one provisional checkpoint, [`Checkpoint::in_progress`].
//! Anything else shows the collapsed root series, which is honest if coarse.
//!
//! The raw Grok cache is kept under [`session::MAX_STATE_BYTES`] (see
//! [`Timeline::bound_grok_cache`]), so a long session still extends it on
//! each tick instead of rescanning.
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
pub use crate::model::categories::SUMMARY_CATEGORY;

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
    /// Provisional point of a Grok turn that is still running: the model
    /// calls written after the last turn in `usage.json`, shown as their
    /// latest root. It has no turn number or end time, and it is replaced by
    /// the turn's own checkpoint once the turn is recorded. Only ever set on
    /// the last checkpoint of a [`Timeline::view`], never in a cache, and
    /// left out of JSON when false.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub in_progress: bool,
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
    /// The oldest checkpoints were dropped to keep the cache under the size
    /// cap (Grok only), so the series no longer starts at the first turn.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub trimmed: bool,
}

/// A Grok cache larger than this is compacted before it is saved: the
/// threshold leaves room below [`session::MAX_STATE_BYTES`] for a tick.
const GROK_CACHE_SOFT_BYTES: usize = (session::MAX_STATE_BYTES as usize) * 3 / 4;
/// When compacting is not enough, the oldest checkpoints are dropped until
/// the cache is at most this large, so trimming is rare.
const GROK_CACHE_TRIM_BYTES: usize = (session::MAX_STATE_BYTES as usize) / 2;
/// The newest raw checkpoints are never collapsed or dropped: a late twin of
/// a recent root still finds it, and the latest root stays in the cache.
const GROK_CACHE_TAIL: usize = 8;
/// Categories kept per cached Grok checkpoint; real roots carry about a dozen.
const GROK_CACHE_MAX_CATEGORIES: usize = 64;
/// Bytes kept of a cached Grok root id or category id; real ones are short.
/// With [`GROK_CACHE_MAX_CATEGORIES`] this bounds a checkpoint to about 52 KB
/// of JSON even when every byte is escaped, so [`GROK_CACHE_TAIL`]
/// checkpoints always fit under [`GROK_CACHE_SOFT_BYTES`].
const GROK_CACHE_MAX_ID_BYTES: usize = 128;

thread_local! {
    static FULL_SCANS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Full scans (from rowid 0) started by `load_or_scan*` on this thread, for
/// tests that check a cache is reused.
#[doc(hidden)]
pub fn full_scans() -> usize {
    FULL_SCANS.with(std::cell::Cell::get)
}

fn count_full_scan() {
    FULL_SCANS.with(|n| n.set(n.get() + 1));
}

/// `s` cut to at most `max` bytes on a char boundary.
fn truncate_bytes(s: &mut String, max: usize) {
    if s.len() > max {
        let mut end = max;
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        s.truncate(end);
    }
}

/// Cap what a cached Grok checkpoint keeps from the store (see
/// [`GROK_CACHE_MAX_CATEGORIES`]). A cut root id still matches by twin key
/// in [`Timeline::has_latest_root`].
fn cap_grok_checkpoint(cp: &mut Checkpoint) {
    truncate_bytes(&mut cp.root_id, GROK_CACHE_MAX_ID_BYTES);
    cp.categories.truncate(GROK_CACHE_MAX_CATEGORIES);
    for (id, _) in &mut cp.categories {
        truncate_bytes(id, GROK_CACHE_MAX_ID_BYTES);
    }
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
        Ok(Timeline::load_or_scan_inner(store.into(), path, false)?.unwrap_or_default())
    }

    /// [`load_or_scan`](Self::load_or_scan) for the status line, which runs
    /// on every tick; see [`load_or_scan_cached_at`](Self::load_or_scan_cached_at).
    /// An empty `agent_id` gives `None`.
    pub fn load_or_scan_cached<'a>(store: impl Into<SessionRef<'a>>, agent_id: &str) -> Result<Option<Timeline>> {
        if agent_id.is_empty() {
            return Ok(None);
        }
        Timeline::load_or_scan_cached_at(store, &cache_path(agent_id))
    }

    /// [`load_or_scan_at`](Self::load_or_scan_at) for the status line: `None`
    /// instead of a full scan when there is no usable cache and the state dir
    /// cannot be written (a scan that can never be saved would repeat on
    /// every tick). For Grok, a cache that is missing, unreadable, or over
    /// [`session::MAX_STATE_BYTES`] is rebuilt, bounded (see
    /// [`bound_grok_cache`](Self::bound_grok_cache)) and saved over the old
    /// file; the trend is skipped (`None`) only when that rebuilt cache
    /// cannot be saved or read back. A Cursor cache is not bounded: one that
    /// cannot be read back is rescanned on each tick, as before.
    pub fn load_or_scan_cached_at<'a>(store: impl Into<SessionRef<'a>>, path: &Path) -> Result<Option<Timeline>> {
        Timeline::load_or_scan_inner(store.into(), path, true)
    }

    fn load_or_scan_inner(store: SessionRef<'_>, path: &Path, need_saveable: bool) -> Result<Option<Timeline>> {
        let cached = Timeline::load(path);
        let (mut t, from_cache) = match &cached {
            Some(c) if c.is_valid_for(store)? => (c.clone(), true),
            _ => (Timeline::new(store), false),
        };
        if need_saveable && !from_cache && !path.parent().is_some_and(session::dir_writable) {
            return Ok(None);
        }
        if !from_cache {
            count_full_scan();
        }
        t.extend(store)?;
        if from_cache && !t.has_latest_root(store)? {
            count_full_scan();
            t = Timeline::scan(store)?;
        }
        let grok = matches!(store, SessionRef::Grok(_));
        if grok {
            t.bound_grok_cache()?;
        }
        if cached.as_ref() != Some(&t) {
            let saved = t.save(path).is_ok();
            // A rebuilt Grok cache that cannot be read back would be rebuilt
            // again on every tick.
            if need_saveable && grok && !from_cache && !(saved && Timeline::load(path).is_some()) {
                return Ok(None);
            }
        }
        Ok(Some(t))
    }

    /// Keep a raw Grok timeline small enough to be saved and read back
    /// (at most [`GROK_CACHE_SOFT_BYTES`] as JSON). First, roots that
    /// [`grok_segments`] would merge anyway are dropped: within a run of
    /// roots with the same usage and no message-count drop only the last is
    /// kept, plus the first when it is a drop (it carries the compaction).
    /// That leaves the Grok view unchanged. If that is not enough, the oldest
    /// checkpoints are dropped down to [`GROK_CACHE_TRIM_BYTES`] and
    /// [`Timeline::trimmed`] is set, so the view no longer matches turns.
    /// The last [`GROK_CACHE_TAIL`] checkpoints are kept (not collapsed or
    /// dropped). Every checkpoint first has its root id, category ids and
    /// category count capped (see [`GROK_CACHE_MAX_CATEGORIES`]), far above
    /// anything a real store writes, so a hostile store cannot make the tail
    /// alone pass the cap. Should it still, only the newest checkpoint is
    /// kept, without categories: the cache stays loadable and records the
    /// scan position, so later ticks reuse it (no trend) instead of
    /// rescanning until the store changes.
    pub fn bound_grok_cache(&mut self) -> Result<()> {
        self.checkpoints.iter_mut().for_each(cap_grok_checkpoint);
        if serde_json::to_vec(self)?.len() <= GROK_CACHE_SOFT_BYTES {
            return Ok(());
        }
        let cps = std::mem::take(&mut self.checkpoints);
        let tail_from = cps.len().saturating_sub(GROK_CACHE_TAIL);
        let mut keep = vec![true; cps.len()];
        for i in 0..tail_from {
            let next_merges = cps
                .get(i + 1)
                .is_some_and(|n| n.used_tokens == cps[i].used_tokens && n.message_count >= cps[i].message_count);
            let is_drop = i > 0 && cps[i].message_count < cps[i - 1].message_count;
            keep[i] = !next_merges || is_drop;
        }
        self.checkpoints = cps.into_iter().zip(keep).filter_map(|(c, k)| k.then_some(c)).collect();
        let mut len = serde_json::to_vec(self)?.len();
        while len > GROK_CACHE_SOFT_BYTES {
            let n = self.checkpoints.len();
            let droppable = n.saturating_sub(GROK_CACHE_TAIL);
            if droppable == 0 {
                break;
            }
            // Drop in proportion to the excess over the trim target.
            let per = len / n.max(1);
            let excess = len.saturating_sub(GROK_CACHE_TRIM_BYTES);
            let drop = excess.div_ceil(per.max(1)).clamp(1, droppable);
            self.checkpoints.drain(..drop);
            self.trimmed = true;
            len = serde_json::to_vec(self)?.len();
        }
        if len > GROK_CACHE_SOFT_BYTES {
            let last = self.checkpoints.pop().map(|c| Checkpoint { categories: Vec::new(), ..c });
            self.checkpoints = last.into_iter().collect();
            self.trimmed = true;
        }
        Ok(())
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
            in_progress: false,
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
                grok_view(self, turns.as_ref(), &compactions)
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

/// Match `turns` (oldest first) to `segs` one to one: a compaction turn (id
/// in `compactions`) takes one compaction segment; another turn takes one
/// segment per model call, none of them a compaction, and its `inputTokens`
/// plus `outputTokens` must equal the sum of their used tokens exactly (in
/// the capture a root's used tokens were its call's input plus output: one
/// call 29462 + 296 = 29758, two calls 59787 + 145 = 29914 + 30018). A turn
/// without calls that is not a compaction takes none. The first segment can
/// never be flagged (there is no earlier root to drop from), so a compaction
/// turn there is taken on the turn's word.
///
/// Segments left over after the last turn belong to a turn that is still
/// running: its `usage.json` entry is written when it ends, its roots as it
/// goes. They become one provisional checkpoint, the newest of them, marked
/// [`Checkpoint::in_progress`], after the exactly matched turns:
///
/// - one leftover segment is always taken (also a compaction whose entry
///   has not landed, which keeps its flag);
/// - two or more are taken only when none is a compaction and at least one
///   turn was matched before them. Every matched turn passed the exact
///   token check, which is the evidence that `usage.json` is in step with
///   the roots up to there; with no matched turn there is none, and a
///   compaction among several leftovers is not what one running turn
///   writes.
///
/// `None` otherwise, and whenever a turn does not match: equal usage across
/// two calls (merged segments, which also break the sums when the counts
/// happen to cancel out), a truncated `usage.json`, or anything else that
/// would shift turns against roots.
fn align_turns(segs: &[Checkpoint], turns: &[UsageTurn], compactions: &HashSet<String>) -> Option<Vec<Checkpoint>> {
    let mut out = Vec::with_capacity(turns.len() + 1);
    let mut i = 0usize;
    for t in turns {
        let is_compaction = t.id.as_ref().is_some_and(|id| compactions.contains(id));
        let take = if is_compaction { 1 } else { usize::try_from(t.model_calls).ok()? };
        if take == 0 {
            continue;
        }
        let run = segs.get(i..i.checked_add(take)?)?;
        let agrees = |(k, s): (usize, &Checkpoint)| s.compaction == is_compaction || (i + k == 0 && is_compaction);
        if !run.iter().enumerate().all(agrees) {
            return None;
        }
        // Each call's root holds that call's input plus output, so the
        // turn's totals must equal the sum over its segments exactly; an
        // overflow on either side never matches.
        let sizes = run.iter().try_fold(0u64, |n, s| n.checked_add(s.used_tokens));
        if !is_compaction && (sizes.is_none() || sizes != t.input_tokens.checked_add(t.output_tokens)) {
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
    let running = match &segs[i..] {
        [] => None,
        [only] => Some(only),
        rest if !out.is_empty() && rest.iter().all(|s| !s.compaction) => rest.last(),
        _ => return None,
    };
    out.extend(running.map(|s| Checkpoint { in_progress: true, ..s.clone() }));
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
/// when they line up exactly with `usage.json` (see [`align_turns`]); then
/// each checkpoint is a turn, oldest first, with its end time, and
/// compaction turns are flagged, followed by one [`Checkpoint::in_progress`]
/// point when a turn is still running. When they do not line up, when
/// `usage.json` is missing, malformed, or not [`grok::UsageTurns::complete`],
/// or when the cache was [`Timeline::trimmed`], the collapsed root series is
/// shown with compactions from message-count drops. With no root usage at
/// all, `usage.json` alone is used.
pub fn grok_view(raw: Timeline, turns: Option<&grok::UsageTurns>, compactions: &HashSet<String>) -> Timeline {
    let segs = grok_segments(&raw.checkpoints);
    let checkpoints = match turns {
        Some(u) if segs.is_empty() => turns_only(&u.turns, compactions),
        Some(u) if u.complete && !raw.trimmed => align_turns(&segs, &u.turns, compactions).unwrap_or(segs),
        _ => segs,
    };
    let derived = checkpoints != raw.checkpoints;
    Timeline { checkpoints, derived, ..raw }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seg(used_tokens: u64) -> Checkpoint {
        Checkpoint { used_tokens, ..Checkpoint::default() }
    }

    fn turn(number: u64, input_tokens: u64, output_tokens: u64, model_calls: u64) -> UsageTurn {
        UsageTurn { number, input_tokens, output_tokens, model_calls, ..UsageTurn::default() }
    }

    #[test]
    fn capped_grok_tail_always_fits_even_fully_escaped() {
        // Worst case: every byte of every id escapes to six bytes of JSON.
        let id = "\u{1}".repeat(4 * GROK_CACHE_MAX_ID_BYTES);
        let cp = Checkpoint {
            root_id: id.clone(),
            categories: (0..4 * GROK_CACHE_MAX_CATEGORIES as u64).map(|n| (id.clone(), u64::MAX - n)).collect(),
            used_tokens: u64::MAX,
            ..Checkpoint::default()
        };
        let mut t = Timeline {
            store_path: Some("/".repeat(4096)),
            checkpoints: (0..GROK_CACHE_TAIL as u64).map(|n| Checkpoint { used_tokens: n + 1, ..cp.clone() }).collect(),
            ..Timeline::default()
        };
        t.bound_grok_cache().unwrap();
        assert_eq!(t.checkpoints.len(), GROK_CACHE_TAIL);
        assert!(!t.trimmed);
        assert!(serde_json::to_vec(&t).unwrap().len() <= GROK_CACHE_SOFT_BYTES);
        let c = &t.checkpoints[0];
        assert_eq!((c.root_id.len(), c.categories.len()), (GROK_CACHE_MAX_ID_BYTES, GROK_CACHE_MAX_CATEGORIES));
    }

    #[test]
    fn truncation_keeps_char_boundaries() {
        let mut s = "a\u{e9}".repeat(100);
        truncate_bytes(&mut s, 4);
        assert_eq!(s, "a\u{e9}a");
    }

    #[test]
    fn token_sums_that_overflow_never_align() {
        let none = HashSet::new();
        // Both sums overflow: `None == None` must not count as a match.
        let segs = [seg(u64::MAX), seg(1)];
        assert_eq!(align_turns(&segs, &[turn(1, u64::MAX, 1, 2)], &none), None);
        // Only one side overflows.
        assert_eq!(align_turns(&segs, &[turn(1, 5, 1, 2)], &none), None);
        assert_eq!(align_turns(&[seg(5), seg(1)], &[turn(1, u64::MAX, 1, 2)], &none), None);
        // Control: sums that fit and agree are matched.
        let got = align_turns(&[seg(5), seg(1)], &[turn(1, 4, 2, 2)], &none).unwrap();
        assert_eq!(got.iter().map(|c| (c.turn, c.used_tokens)).collect::<Vec<_>>(), vec![(Some(1), 1)]);
    }

    /// (turn, used tokens, compaction, in progress) of each checkpoint.
    fn points(cps: &[Checkpoint]) -> Vec<(Option<u64>, u64, bool, bool)> {
        cps.iter().map(|c| (c.turn, c.used_tokens, c.compaction, c.in_progress)).collect()
    }

    #[test]
    fn leftover_segments_become_one_in_progress_point() {
        let none = HashSet::new();
        let drop = |used| Checkpoint { compaction: true, ..seg(used) };
        let turns = [turn(1, 90, 10, 1), turn(2, 250, 20, 2)];
        let done = [seg(100), seg(130), seg(140)];
        let with = |extra: &[Checkpoint]| [&done[..], extra].concat();
        let matched = vec![(Some(1), 100, false, false), (Some(2), 140, false, false)];

        // Nothing left over: no provisional point.
        assert_eq!(points(&align_turns(&done, &turns, &none).unwrap()), matched);
        // One, two, or five calls into the next turn: always one point, the
        // newest call, after the same exactly matched turns.
        for extra in [&[seg(150)][..], &[seg(150), seg(160)], &[seg(150), seg(160), seg(170), seg(180), seg(190)]] {
            let got = align_turns(&with(extra), &turns, &none).unwrap();
            let last = extra.last().unwrap().used_tokens;
            assert_eq!(points(&got), [&matched[..], &[(None, last, false, true)]].concat());
            assert_eq!(got.last().unwrap().ended_at_ms, None);
        }
        // A lone leftover compaction (its entry has not landed) keeps its flag.
        let got = align_turns(&with(&[drop(140)]), &turns, &none).unwrap();
        assert_eq!(points(&got).last(), Some(&(None, 140, true, true)));
        // A compaction among several leftovers is not one running turn.
        assert_eq!(align_turns(&with(&[drop(140), seg(150)]), &turns, &none), None);
        assert_eq!(align_turns(&with(&[seg(150), drop(150)]), &turns, &none), None);
        // Several leftovers with no matched turn before them: no evidence
        // that usage.json is in step, so no match. One is still taken.
        assert_eq!(align_turns(&[seg(100), seg(130)], &[], &none), None);
        assert_eq!(points(&align_turns(&[seg(100)], &[], &none).unwrap()), vec![(None, 100, false, true)]);
        // A turn that does not match is still no match, leftovers or not.
        assert_eq!(align_turns(&with(&[seg(150), seg(160)]), &[turn(1, 90, 10, 1), turn(2, 250, 21, 2)], &none), None);
        // Turns that need more segments than there are: no match.
        assert_eq!(align_turns(&done[..2], &turns, &none), None);
    }

    #[test]
    fn in_progress_is_left_out_of_json_unless_set() {
        let json = serde_json::to_string(&seg(1)).unwrap();
        assert!(!json.contains("in_progress"), "{json}");
        let running = Checkpoint { in_progress: true, ..seg(1) };
        let json = serde_json::to_string(&running).unwrap();
        assert!(json.contains(r#""in_progress":true"#), "{json}");
        assert_eq!(serde_json::from_str::<Checkpoint>(&json).unwrap(), running);
        // A cache written before the field existed still loads.
        let old = r#"{"rowid":1,"root_id":"r","message_count":2,"used_tokens":3,"max_tokens":4,"categories":[],"compaction":false}"#;
        assert!(!serde_json::from_str::<Checkpoint>(old).unwrap().in_progress);
    }
}
