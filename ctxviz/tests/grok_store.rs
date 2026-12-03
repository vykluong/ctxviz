//! The Grok session reader over synthetic `session.sqlite` databases: lookup
//! by id, breakdown decode through `SessionStore`, a missing manifest, an
//! oversized blob, invalid ids, views posing as tables, malformed or NULL
//! manifests, bad root ids, a concurrent writer, read-only session dirs
//! (also behind a symlink), and the doctor report.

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
    b.manifest("dangling", &"cd".repeat(32));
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

/// A raw `ItemTable` manifest row; `value` is bound as given.
fn raw_manifest(path: &std::path::Path, value: rusqlite::types::Value) {
    let c = Connection::open(path).unwrap();
    c.execute("insert into ItemTable values('agentHost:sessionManifest', ?)", [value]).unwrap();
}

#[test]
fn null_or_numeric_manifest_is_missing() {
    use rusqlite::types::Value;
    for (n, value) in [Value::Null, Value::Integer(5), Value::Real(1.5)].into_iter().enumerate() {
        let dir = TempDir::new("grok-null-manifest");
        let path = GrokSessionBuilder::create_at(&dir.join("session.sqlite")).finish();
        raw_manifest(&path, value);
        let store = SessionStore::open(&path).unwrap();
        assert!(matches!(store.session().token_details().unwrap(), DetailsLookup::Missing), "case {n}");
        assert!(store.session().head().unwrap().is_none(), "case {n}");
        assert_eq!(store.session().latest_root_id().unwrap(), None, "case {n}");
    }
}

#[test]
fn malformed_manifest_json_is_a_clean_error() {
    use rusqlite::types::Value;
    let cases = [
        "{not json",
        // serde_json quotes the offending string; the error must not carry it raw.
        "{\"latestRootBlobIdHex\": \"\", \"createdAtMs\": \"\u{1b}]0;pwn\u{7}\"}",
    ];
    for body in cases {
        let dir = TempDir::new("grok-bad-manifest");
        let path = GrokSessionBuilder::create_at(&dir.join("session.sqlite")).finish();
        raw_manifest(&path, Value::Text(body.into()));
        let store = SessionStore::open(&path).unwrap();
        let err = format!("{:#}", store.session().token_details().unwrap_err());
        assert!(err.contains("not the expected JSON"), "{err}");
        assert!(ctxviz::text::is_clean(&err), "{err:?}");
        assert!(store.session().head().is_err());
    }
}

#[test]
fn root_id_must_be_64_hex_digits() {
    let bad = [
        "cd".to_string(),
        "ab".repeat(31),
        "ab".repeat(33),
        "zz".repeat(32),
        format!("{}\u{1b}]0;pwn\u{7}", "a".repeat(55)),
    ];
    for id in &bad {
        let dir = TempDir::new("grok-bad-root");
        let b = GrokSessionBuilder::create(&dir, "s");
        b.manifest("s", id);
        let store = SessionStore::open(b.finish()).unwrap();
        for err in [
            format!("{:#}", store.session().token_details().unwrap_err()),
            format!("{:#}", store.session().head().unwrap_err()),
            format!("{:#}", store.session().latest_root_id().unwrap_err()),
        ] {
            assert!(err.contains("latestRootBlobIdHex is not a 64-digit hex blob id"), "{err}");
            assert!(!err.contains(id.as_str()) && !err.contains("pwn"), "{err:?}");
        }
    }
    // Uppercase is accepted; the missing blob is then the transient case.
    let dir = TempDir::new("grok-upper-root");
    let b = GrokSessionBuilder::create(&dir, "s");
    b.manifest("s", &"CD".repeat(32));
    let store = SessionStore::open(b.finish()).unwrap();
    let err = format!("{:#}", store.session().token_details().unwrap_err());
    assert!(err.contains("not visible yet"), "{err}");
}

#[test]
fn reader_sees_last_commit_while_a_writer_holds_the_wal() {
    use common::{hex, root_blob, Details};
    let home = TempDir::new("grok-concurrent");
    let path = write_synthetic_grok_session(&home);
    let original = GrokStore::open(&path).unwrap().latest_root_id().unwrap().unwrap();

    let writer = Connection::open(&path).unwrap();
    // No checkpoints: the committed change below stays in the WAL only.
    writer.execute_batch("pragma wal_autocheckpoint=0;").unwrap();
    let manifest = |id: &str| format!(r#"{{"sessionId":"s","latestRootBlobIdHex":"{id}"}}"#);
    let in_wal = hex(&synthetic::root_id(2, 0));
    let ids = [synthetic::message_id(1), synthetic::message_id(2)];
    let details = Details { used: 4400, max: synthetic_grok::MAX_TOKENS, categories: &synthetic_grok::BREAKDOWN };
    writer.execute_batch("begin immediate").unwrap();
    writer
        .execute(
            "insert into cursorDiskKV values(?, ?)",
            rusqlite::params![
                format!("agentKv:blob:{in_wal}"),
                root_blob(&ids, 0, Some(&details), synthetic::CREATED_AT)
            ],
        )
        .unwrap();
    writer.execute("update ItemTable set value=? where key='agentHost:sessionManifest'", [manifest(&in_wal)]).unwrap();
    writer.execute_batch("commit").unwrap();
    let mut wal = path.clone().into_os_string();
    wal.push("-wal");
    assert!(std::fs::metadata(&wal).unwrap().len() > 0, "the commit did not reach the WAL");
    // The main file alone still has the original manifest.
    let main_only = Connection::open_with_flags(
        format!("file:{}?immutable=1", path.display()),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_URI,
    )
    .unwrap();
    let raw: Vec<u8> = main_only
        .query_row("select value from ItemTable where key='agentHost:sessionManifest'", [], |r| r.get(0))
        .unwrap();
    assert!(String::from_utf8(raw).unwrap().contains(&original), "the commit was checkpointed");
    drop(main_only);

    // A second change, held uncommitted; a tiny cache spills it into the WAL.
    writer.execute_batch("pragma cache_size=1; begin immediate;").unwrap();
    for i in 0..200 {
        writer.execute("insert into cursorDiskKV values(?, zeroblob(4096))", [format!("agentKv:blob:pad{i}")]).unwrap();
    }
    let uncommitted = "ee".repeat(32);
    writer
        .execute("update ItemTable set value=? where key='agentHost:sessionManifest'", [manifest(&uncommitted)])
        .unwrap();

    // The reader sees the committed-in-WAL state, not the uncommitted one.
    let start = std::time::Instant::now();
    let store = SessionStore::open(&path).unwrap();
    assert_eq!(store.session().latest_root_id().unwrap(), Some(in_wal.clone()));
    let DetailsLookup::Found(td) = store.session().token_details().unwrap() else { panic!("no token details") };
    assert_eq!(td.used_tokens, 4400);
    assert_eq!(store.session().max_pos().unwrap(), 5);
    assert!(start.elapsed() < std::time::Duration::from_secs(2), "{:?}", start.elapsed());
    drop(store);

    writer.execute_batch("commit").unwrap();
    // A fresh read after the commit sees it.
    assert_eq!(GrokStore::open(&path).unwrap().latest_root_id().unwrap(), Some(uncommitted));
}

/// Restores a dir's mode on drop, so the temp dir stays removable.
struct RestoreMode(std::path::PathBuf, u32);

impl Drop for RestoreMode {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(self.1));
    }
}

/// Make `dir` read-only; `None` when writes still succeed (root).
fn read_only(dir: &std::path::Path) -> Option<RestoreMode> {
    use std::os::unix::fs::PermissionsExt;
    let guard = RestoreMode(dir.to_path_buf(), 0o755);
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o555)).unwrap();
    let probe = dir.join("probe");
    if std::fs::write(&probe, b"").is_ok() {
        let _ = std::fs::remove_file(&probe);
        eprintln!("skipping: the read-only dir is still writable (running as root?)");
        return None;
    }
    Some(guard)
}

fn sidecar(path: &std::path::Path, suffix: &str) -> std::path::PathBuf {
    let mut p = path.as_os_str().to_owned();
    p.push(suffix);
    p.into()
}

#[test]
fn read_only_dir_without_wal_falls_back_to_immutable() {
    let home = TempDir::new("grok-ro-dir");
    let path = write_synthetic_grok_session(&home);
    // The builder's connection closed cleanly: no sidecars remain.
    for s in ["-wal", "-shm"] {
        assert!(!sidecar(&path, s).exists(), "{s} left behind");
    }
    let dir = path.parent().unwrap();
    let Some(_guard) = read_only(dir) else { return };

    // A plain read-only open of the WAL database cannot create -wal/-shm;
    // the bundled SQLite reports SQLITE_READONLY_DIRECTORY.
    let plain = Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .and_then(|c| c.query_row("select count(*) from sqlite_master", [], |r| r.get::<_, i64>(0)));
    let Err(rusqlite::Error::SqliteFailure(f, _)) = &plain else { panic!("plain open: {plain:?}") };
    assert!(
        f.code == rusqlite::ErrorCode::CannotOpen || f.extended_code == rusqlite::ffi::SQLITE_READONLY_DIRECTORY,
        "plain open: {plain:?}"
    );

    // GrokStore retries with immutable=1 and reads the whole session.
    let store = SessionStore::open(&path).unwrap();
    let DetailsLookup::Found(td) = store.session().token_details().unwrap() else { panic!("no token details") };
    assert_eq!(td.used_tokens, synthetic_grok::USED_TOKENS);
    assert!(store.session().head().unwrap().is_some());
    drop(store);
    for s in ["-wal", "-shm"] {
        assert!(!sidecar(&path, s).exists(), "{s} created");
    }
}

#[test]
fn read_only_dir_with_wal_does_not_fall_back() {
    let home = TempDir::new("grok-ro-wal");
    let src = write_synthetic_grok_session(&home);
    // Copy the database and a non-empty -wal (but no -shm) while a writer
    // holds them open, so the WAL has frames the main file lacks.
    let writer = Connection::open(&src).unwrap();
    writer.execute("insert into cursorDiskKV values('agentKv:blob:late', x'00')", []).unwrap();
    let dir = home.join("copy");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("session.sqlite");
    std::fs::copy(&src, &path).unwrap();
    std::fs::copy(sidecar(&src, "-wal"), sidecar(&path, "-wal")).unwrap();
    drop(writer);
    let Some(_guard) = read_only(&dir) else { return };
    let err = format!("{:#}", GrokStore::open(&path).err().expect("opened despite a -wal it cannot index"));
    // SQLITE_CANTOPEN: -shm cannot be created next to the existing -wal.
    assert!(err.to_lowercase().contains("unable to open"), "{err}");
}

#[test]
fn symlinked_db_with_wal_beside_the_target_does_not_fall_back() {
    let home = TempDir::new("grok-ro-symlink");
    let src = write_synthetic_grok_session(&home);
    // The real dir: the database and a non-empty -wal, no -shm, read-only.
    let writer = Connection::open(&src).unwrap();
    writer.execute("insert into cursorDiskKV values('agentKv:blob:late', x'00')", []).unwrap();
    let real_dir = home.join("real");
    std::fs::create_dir_all(&real_dir).unwrap();
    let real = real_dir.join("session.sqlite");
    std::fs::copy(&src, &real).unwrap();
    std::fs::copy(sidecar(&src, "-wal"), sidecar(&real, "-wal")).unwrap();
    drop(writer);
    // The link lives in a dir with no -wal of its own.
    let link_dir = home.join("link");
    std::fs::create_dir_all(&link_dir).unwrap();
    let link = link_dir.join("session.sqlite");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    assert!(!sidecar(&link, "-wal").exists());
    let Some(_guard) = read_only(&real_dir) else { return };
    let err = format!("{:#}", GrokStore::open(&link).err().expect("took the immutable fallback through a symlink"));
    assert!(err.to_lowercase().contains("unable to open"), "{err}");
    assert!(!sidecar(&link, "-wal").exists() && !sidecar(&link, "-shm").exists());
}

#[test]
fn doctor_reports_a_valid_grok_session() {
    use ctxviz::commands::{doctor, StoreArgs};
    let home = TempDir::new("grok-doctor");
    let path = write_synthetic_grok_session(&home);
    let args =
        doctor::Args { store: StoreArgs { chat: None, cwd: None, latest: false, source: None }, depth: 4, repeat: 3 };
    let mut out = Vec::new();
    let code = doctor::report(&path, &args, &mut out).unwrap();
    let text = String::from_utf8(out).unwrap();
    assert_eq!(code, 0, "{text}");
    assert!(ctxviz::text::is_clean(&text), "{text:?}");
    let root = common::hex(&synthetic::root_id(1, 0));
    for line in [
        "source: grok".to_string(),
        format!("sessionId: {}", synthetic_grok::SESSION_ID),
        format!("title: {}", synthetic_grok::TITLE),
        format!("model: {}", synthetic_grok::MODEL),
        "blobs: 4 (max rowid 4)".to_string(),
        format!("latestRootBlobIdHex: {root}"),
        "structural root test: pass".to_string(),
        "message ids: 2".to_string(),
        format!(
            "token details: used {} / max {}, 3 categories",
            synthetic_grok::USED_TOKENS,
            synthetic_grok::MAX_TOKENS
        ),
    ] {
        assert!(text.contains(&line), "missing {line:?} in\n{text}");
    }
    assert!(!text.contains("WARN"), "{text}");
}
