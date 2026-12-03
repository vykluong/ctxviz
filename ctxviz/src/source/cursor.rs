//! Cursor backend: session reads over a cursor-agent `store.db`
//! ([`crate::store::Store`], which stays the low-level reader).

use super::{DetailsLookup, SessionHead};
use crate::model::breakdown;
use crate::store::Store;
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
