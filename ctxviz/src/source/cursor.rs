//! Cursor backend: session reads over a cursor-agent `store.db`
//! ([`crate::store::Store`], which stays the low-level reader).

use super::{CheckpointRoot, DetailsLookup, SessionHead};
use crate::model::breakdown::{self, RootInfo};
use crate::store::Store;
use crate::{pb, schema};
use anyhow::{Context, Result};

/// meta -> latestRootBlobId -> root blob -> full root decode.
pub fn head(store: &Store) -> Result<Option<SessionHead>> {
    let meta = store.meta()?;
    let root_id = meta.latest_root_blob_id.clone().unwrap_or_default();
    let Some(root) = store.blob(&root_id)? else { return Ok(None) };
    let root = breakdown::decode_root(&root).context("decoding latest root blob")?;
    Ok(Some(SessionHead { meta, root }))
}

/// meta -> latestRootBlobId -> root blob -> field 5 only.
pub fn token_details(store: &Store) -> Result<DetailsLookup> {
    let Some(root_id) = store.latest_root_id().context("reading meta")? else {
        return Ok(DetailsLookup::Missing);
    };
    // The meta update and the root insert can be separate transactions:
    // treat a dangling root id as transient (an error, not "missing").
    let blob = store.blob(&root_id)?.with_context(|| format!("root blob {root_id} not visible yet"))?;
    Ok(match breakdown::token_details_only(&blob) {
        Ok(Some(td)) => DetailsLookup::Found(td),
        Ok(None) => DetailsLookup::Missing,
        Err(e) => DetailsLookup::Undecodable(e.context("decoding root token details")),
    })
}

/// Cheap pre-filter before the structural root test: message blobs are JSON.
fn maybe_root(data: &[u8]) -> bool {
    !matches!(data.iter().find(|b| !b.is_ascii_whitespace()), None | Some(b'{') | Some(b'['))
}

/// Full decode of `data` if it is a root blob; `None` for message blobs,
/// other records, and roots that fail to decode.
pub(super) fn decode_checkpoint(data: &[u8]) -> Option<RootInfo> {
    if !maybe_root(data) || !schema::is_root(data) {
        return None;
    }
    breakdown::decode_root(data).ok()
}

/// Field 26 of a root blob.
pub(super) fn created_at(data: &[u8]) -> Option<u64> {
    pb::find_first(data, schema::root::CREATED_AT).ok()??.as_u64()
}

/// Blob `id`, decoded if it is a root (see [`decode_checkpoint`]).
pub fn checkpoint_root(store: &Store, id: &str) -> Result<Option<RootInfo>> {
    Ok(store.blob(id)?.as_deref().and_then(decode_checkpoint))
}

/// Field 26 of blob `id`, read without a full root decode.
pub fn root_created_at(store: &Store, id: &str) -> Result<Option<u64>> {
    Ok(store.blob(id)?.as_deref().and_then(created_at))
}

/// Stream blobs with rowid > `after_rowid` in rowid order, decoding roots.
pub fn for_each_checkpoint(
    store: &Store,
    after_rowid: i64,
    mut f: impl FnMut(i64, Option<CheckpointRoot>) -> Result<()>,
) -> Result<()> {
    store.for_each_row(after_rowid, |row| {
        let root = decode_checkpoint(&row.data).map(|info| CheckpointRoot { id: row.id, info });
        f(row.rowid, root)
    })
}
