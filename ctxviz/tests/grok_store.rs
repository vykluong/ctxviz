//! The Grok session reader over synthetic `session.sqlite` databases: lookup
//! by id, breakdown decode through `SessionStore`, a missing manifest, an
//! oversized blob, invalid ids, and views posing as tables.

mod common;

use common::{synthetic, synthetic_grok, write_synthetic_grok_session, GrokSessionBuilder, TempDir};
use ctxviz::model::snapshot::{Snapshot, SnapshotOptions};
use ctxviz::source::grok::{self, GrokStore};
use ctxviz::source::{DetailsLookup, SessionStore, SourceKind};
use ctxviz::store;
use rusqlite::Connection;

#[test]
fn lookup_by_id() {
    let home = TempDir::new("grok-lookup");
    let path = write_synthetic_grok_session(&home);
    assert_eq!(grok::session_db_in(&home, synthetic_grok::SESSION_ID), Some(path.clone()));
    assert!(path.ends_with(format!("agent-host/sessions/{}/session.sqlite", synthetic_grok::SESSION_ID)));
    assert_eq!(grok::session_db_in(&home, "00000000-0000-4000-8000-000000000000"), None);
    // A dir without the database is not a session.
    std::fs::create_dir_all(grok::sessions_dir(&home).join("empty-session")).unwrap();
    assert_eq!(grok::session_db_in(&home, "empty-session"), None);
}

#[test]
fn invalid_ids_find_nothing() {
    let home = TempDir::new("grok-invalid");
    write_synthetic_grok_session(&home);
    // A traversal id must not reach a real database elsewhere in the tree.
    let id = format!("../sessions/{}", synthetic_grok::SESSION_ID);
    for bad in ["", ".", "..", "../x", ".hidden", "a/b", id.as_str()] {
        assert_eq!(grok::session_db_in(&home, bad), None, "{bad:?}");
        let err = grok::try_session_db(bad).unwrap_err().to_string();
        assert!(err.contains("invalid session id"), "{err}");
    }
}

#[test]
fn breakdown_decodes_through_session_store() {
    let home = TempDir::new("grok-decode");
    let path = write_synthetic_grok_session(&home);
    let store = SessionStore::open(&path).unwrap();
    assert_eq!(store.kind(), SourceKind::Grok);
    assert_eq!(store.path(), path);
    let s = store.session();

    let DetailsLookup::Found(td) = s.token_details().unwrap() else { panic!("no token details") };
    assert_eq!((td.used_tokens, td.max_tokens), (synthetic_grok::USED_TOKENS, synthetic_grok::MAX_TOKENS));
    let cats: Vec<_> = td.categories.iter().map(|c| (c.id.as_str(), c.label.as_str(), c.estimated_tokens)).collect();
    assert_eq!(cats, synthetic_grok::BREAKDOWN);

    let head = s.head().unwrap().unwrap();
    let info = head.info();
    assert_eq!(info.id.as_deref(), Some(synthetic_grok::SESSION_ID));
    assert_eq!(info.name.as_deref(), Some(synthetic_grok::TITLE));
    assert_eq!(info.model.as_deref(), Some(synthetic_grok::MODEL));
    assert_eq!(info.created_at, Some(synthetic::CREATED_AT));
    assert_eq!(head.root.message_ids.len(), 2);
    let msg = s.message(&head.root.message_ids[1]).unwrap().unwrap();
    assert!(String::from_utf8(msg).unwrap().contains("7 gadgets"));

    // Checkpoint scan: four blob rows, two of them roots, one with usage.
    assert_eq!(s.max_pos().unwrap(), 4);
    let mut seen = Vec::new();
    s.for_each_checkpoint(0, |pos, root| {
        seen.push((pos, root.map(|r| r.info.details.is_some())));
        Ok(())
    })
    .unwrap();
    assert_eq!(seen, vec![(1, None), (2, Some(false)), (3, None), (4, Some(true))]);

    let snap = Snapshot::load(&store, SnapshotOptions { tree: true, timeline: false }).unwrap().unwrap();
    assert_eq!(snap.used, synthetic_grok::USED_TOKENS);
}

#[test]
fn missing_manifest_is_missing_not_an_error() {
    let dir = TempDir::new("grok-no-manifest");
    let b = GrokSessionBuilder::create_at(&dir.join("session.sqlite"));
    b.blob("ab", b"\x0a\x00");
    let path = b.finish();
    let store = SessionStore::open(&path).unwrap();
    assert!(matches!(store.session().token_details().unwrap(), DetailsLookup::Missing));
    assert!(store.session().head().unwrap().is_none());
    assert_eq!(store.session().latest_root_id().unwrap(), None);

    // A manifest naming a root that is not there yet is transient.
    let b = GrokSessionBuilder::create(&dir, "dangling");
    b.manifest("dangling", "cd");
    let store = SessionStore::open(b.finish()).unwrap();
    let err = format!("{:#}", store.session().token_details().unwrap_err());
    assert!(err.contains("not visible yet"), "{err}");
    assert!(store.session().head().unwrap().is_none());
}

#[test]
fn oversize_blob_is_refused() {
    let dir = TempDir::new("grok-oversize");
    let path = GrokSessionBuilder::create_at(&dir.join("session.sqlite")).finish();
    let c = Connection::open(&path).unwrap();
    // zeroblob keeps the test cheap.
    c.execute("insert into cursorDiskKV values('agentKv:blob:big', zeroblob(?))", [store::MAX_BLOB_BYTES + 1]).unwrap();
    c.execute(
        "insert into ItemTable values('agentHost:sessionManifest', ?)",
        [r#"{"sessionId":"s","latestRootBlobIdHex":"big"}"#],
    )
    .unwrap();
    drop(c);
    let store = GrokStore::open(&path).unwrap();
    let err = store.blob("big").unwrap_err().to_string();
    assert!(err.contains("limit"), "{err}");
    assert!(SessionStore::open(&path).unwrap().session().token_details().is_err());
    // The scan still reports the row, without its data.
    let mut rows = Vec::new();
    store
        .for_each_row(0, |r| {
            rows.push((r.rowid, r.id, r.data.len()));
            Ok(())
        })
        .unwrap();
    assert_eq!(rows, vec![(1, "big".to_string(), 0)]);
}

#[test]
fn views_and_foreign_schemas_are_rejected() {
    let dir = TempDir::new("grok-schema");
    let path = dir.join("session.sqlite");
    let c = Connection::open(&path).unwrap();
    c.execute_batch(
        "create table cursorDiskKV(key text, value blob); create view ItemTable as select 1 as key, 2 as value;",
    )
    .unwrap();
    drop(c);
    let err = format!("{:#}", GrokStore::open(&path).err().unwrap());
    assert!(err.contains("`ItemTable` is a view"), "{err}");

    // A Cursor store named session.sqlite is not a Grok session.
    let other = TempDir::new("grok-foreign");
    let p = other.join("session.sqlite");
    common::StoreBuilder::create(&p).finish();
    let err = format!("{:#}", SessionStore::open(&p).err().unwrap());
    assert!(err.contains("not a Grok session store"), "{err}");
}
