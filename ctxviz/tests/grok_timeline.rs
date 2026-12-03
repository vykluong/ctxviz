//! The Grok timeline: raw roots grouped into one checkpoint per turn with
//! the `usage.json` and `grok-compactions` sidecars. Covers an ordered
//! multi-turn session with a compaction, a turn still running, missing,
//! malformed, and oversized sidecars, a session with no root usage, hostile
//! text, the cache staying raw, and the Grok status line trend. Every value
//! is invented (see `tests/common`). Binaries run with a temp `HOME` and
//! every dir variable removed, so the real `~/.cursor` and `~/.grok` are
//! never read or written.

mod common;

use common::{grok_turns_session, synthetic, synthetic_grok_turns as st, GrokSessionBuilder, GrokTurn, TempDir};
use ctxviz::model::timeline::Timeline;
use ctxviz::source::grok::{self, GrokStore};
use std::path::Path;

/// (turn, used tokens, compaction) of each checkpoint.
fn series(t: &Timeline) -> Vec<(Option<u64>, u64, bool)> {
    t.checkpoints.iter().map(|c| (c.turn, c.used_tokens, c.compaction)).collect()
}

fn view(path: &Path) -> Timeline {
    let store = GrokStore::open(path).unwrap();
    Timeline::scan(&store).unwrap().view(&store)
}

/// The collapsed root series, shown when the sidecars cannot be used: one
/// point per model call, the compaction from the message-count drop.
const SEGMENTS: [(Option<u64>, u64, bool); 5] =
    [(None, 1000, false), (None, 1500, false), (None, 1800, false), (None, 1800, true), (None, 1200, false)];

#[test]
fn turns_are_ordered_with_times_and_the_compaction() {
    let home = TempDir::new("grok-tl-turns");
    let b = grok_turns_session(&home);
    b.usage_json(&st::TURNS).compactions(&[st::COMPACTION_ID]);
    let path = b.finish();

    let store = GrokStore::open(&path).unwrap();
    let raw = Timeline::scan(&store).unwrap();
    // Every root is distinct, so the raw scan repeats each model call.
    assert_eq!(raw.checkpoints.len(), st::ROOTS.len());
    assert!(!raw.derived);

    let v = raw.clone().view(&store);
    let want: Vec<_> = st::SERIES.iter().map(|&(t, u, c)| (Some(t), u, c)).collect();
    assert_eq!(series(&v), want);
    let ended: Vec<_> = v.checkpoints.iter().map(|c| c.ended_at_ms.unwrap()).collect();
    assert_eq!(ended, st::ENDED_AT_MS);
    // Sizes and categories come from the roots; rowids increase.
    assert!(v.checkpoints.iter().all(|c| c.max_tokens == st::MAX_TOKENS && c.category("system_prompt") == 600));
    assert!(v.checkpoints.windows(2).all(|w| w[0].rowid < w[1].rowid));
    assert_eq!(v.compactions().len(), 1);
    assert_eq!(v.last_delta(), Some(1200 - 1800));
    assert_eq!(v.recent_used(10), vec![1000, 1800, 1800, 1200]);
    assert!(v.derived);
    assert_eq!((v.last_rowid, v.store_created_at), (raw.last_rowid, raw.store_created_at));
}

#[test]
fn cache_stays_raw_and_a_saved_view_is_not_reused() {
    let home = TempDir::new("grok-tl-cache");
    let b = grok_turns_session(&home);
    b.usage_json(&st::TURNS).compactions(&[st::COMPACTION_ID]);
    let path = b.finish();
    let store = GrokStore::open(&path).unwrap();
    let cache = home.join("cache.json");

    let raw = Timeline::load_or_scan_at(&store, &cache).unwrap();
    let saved = Timeline::load(&cache).unwrap();
    assert_eq!(saved, raw);
    assert!(!saved.derived && saved.checkpoints.iter().all(|c| c.turn.is_none()));
    // The raw cache file of a Cursor-like timeline has no new keys.
    let text = std::fs::read_to_string(&cache).unwrap();
    assert!(!text.contains("derived") && !text.contains("ended_at_ms"), "{text}");

    // A view written over the cache (as the TUI may) is rejected and rescanned.
    let v = raw.clone().view(&store);
    v.save(&cache).unwrap();
    assert_eq!(Timeline::load_or_scan_at(&store, &cache).unwrap(), raw);
    assert_eq!(Timeline::load_or_scan_at(&store, &cache).unwrap().view(&store), v);
}

#[test]
fn a_running_turn_keeps_its_roots_after_the_last_recorded_turn() {
    let home = TempDir::new("grok-tl-running");
    let b = grok_turns_session(&home);
    let mut turns = st::TURNS.to_vec();
    turns.retain(|t| t.number <= 2);
    b.usage_json(&turns).compactions(&[]);
    let v = view(&b.finish());
    assert_eq!(
        series(&v),
        vec![(Some(1), 1000, false), (Some(2), 1800, false), (None, 1800, true), (None, 1200, false)]
    );
}

#[test]
fn missing_sidecars_degrade_to_the_root_series() {
    let home = TempDir::new("grok-tl-missing");
    // Neither sidecar.
    let path = grok_turns_session(&home).finish();
    let v = view(&path);
    assert_eq!(series(&v), SEGMENTS);
    assert!(v.checkpoints.iter().all(|c| c.ended_at_ms.is_none()));

    // usage.json without grok-compactions: the zero-call turn 3 is not known
    // to be a compaction, so turns and roots do not line up.
    let other = TempDir::new("grok-tl-no-compactions");
    let b = grok_turns_session(&other);
    b.usage_json(&st::TURNS);
    assert_eq!(series(&view(&b.finish())), SEGMENTS);

    // grok-compactions alone: no turns, so the root series.
    let third = TempDir::new("grok-tl-only-compactions");
    let b = grok_turns_session(&third);
    b.compactions(&[st::COMPACTION_ID]);
    assert_eq!(series(&view(&b.finish())), SEGMENTS);
}

#[test]
fn malformed_and_oversized_sidecars_degrade() {
    let pad = "x".repeat(grok::MAX_USAGE_JSON_BYTES as usize);
    let valid_but_big = format!(r#"{{"turns":{},"pad":"{pad}"}}"#, common::grok_usage_json(&st::TURNS)["turns"]);
    let bad_usage: [&[u8]; 7] = [
        b"{",
        b"[]",
        b"\xff\xfe\x00",
        br#"{"turns":{"0":1}}"#,
        br#"{"turns":["a", 1, null, {"turnNumber":-1}, {"turnNumber":"2"}, {"modelCalls":1}]}"#,
        br#"{"turns":[{"turnNumber":1,"modelCalls":18446744073709551615,"inputTokens":"9"}]}"#,
        valid_but_big.as_bytes(),
    ];
    for (n, body) in bad_usage.iter().enumerate() {
        let home = TempDir::new("grok-tl-bad-usage");
        let b = grok_turns_session(&home);
        b.sidecar("usage.json", body).compactions(&[st::COMPACTION_ID]);
        assert_eq!(series(&view(&b.finish())), SEGMENTS, "case {n}");
    }

    // A directory named usage.json, and an oversized grok-compactions.
    let home = TempDir::new("grok-tl-usage-dir");
    let b = grok_turns_session(&home);
    std::fs::create_dir(b.path.with_file_name("usage.json")).unwrap();
    assert_eq!(series(&view(&b.finish())), SEGMENTS);

    let home = TempDir::new("grok-tl-big-compactions");
    let b = grok_turns_session(&home);
    let mut big = format!("{}\n", st::COMPACTION_ID);
    big.push_str(&"y".repeat(grok::MAX_COMPACTIONS_BYTES as usize));
    b.usage_json(&st::TURNS).sidecar("grok-compactions", big.as_bytes());
    assert_eq!(series(&view(&b.finish())), SEGMENTS);

    // Garbage around the valid lines of grok-compactions is skipped.
    let home = TempDir::new("grok-tl-noisy-compactions");
    let b = grok_turns_session(&home);
    let noisy = format!("\u{1b}]0;pwn\u{7}\n../x\n\n  {}  \r\n\u{fffd}\n", st::COMPACTION_ID);
    b.usage_json(&st::TURNS).sidecar("grok-compactions", noisy.as_bytes());
    assert_eq!(series(&view(&b.finish())).len(), st::SERIES.len());
}

#[test]
fn without_root_usage_the_turns_alone_give_the_series() {
    let home = TempDir::new("grok-tl-turns-only");
    let b = GrokSessionBuilder::create(&home, st::SESSION_ID);
    let ids = [synthetic::message_id(1)];
    let root = common::hex(&synthetic::root_id(1, 0));
    b.blob(&root, &common::root_blob(&ids, 0, None, synthetic::CREATED_AT));
    b.manifest(st::SESSION_ID, &root);
    b.usage_json(&st::TURNS).compactions(&[st::COMPACTION_ID]);
    let v = view(&b.finish());
    // One call: input + output. Two calls: the mean. Compaction: carried.
    assert_eq!(
        series(&v),
        vec![(Some(1), 1000, false), (Some(2), 1570, false), (Some(3), 1570, true), (Some(4), 1200, false)]
    );
    assert_eq!(v.checkpoints[0].ended_at_ms, Some(st::ENDED_AT_MS[0]));
    assert!(v.checkpoints.iter().all(|c| c.categories.is_empty()));
}

#[test]
fn turn_ids_and_times_are_checked_not_trusted() {
    let hostile = "\u{1b}]0;pwn\u{7}\u{202e}";
    let turns: Vec<GrokTurn> =
        st::TURNS.iter().map(|t| GrokTurn { id: if t.number == 1 { "bad\u{1b}[31m" } else { t.id }, ..*t }).collect();
    let home = TempDir::new("grok-tl-hostile-ids");
    let b = grok_turns_session(&home);
    let mut usage = common::grok_usage_json(&turns);
    usage["turns"][1]["endedAt"] = serde_json::json!(format!("2025-01-02T03:04:05Z{hostile}"));
    b.sidecar("usage.json", usage.to_string().as_bytes()).compactions(&[st::COMPACTION_ID]);
    let v = view(&b.finish());
    // The bad id only matters for compaction matching; the bad time is dropped.
    assert_eq!(series(&v).iter().map(|s| s.1).collect::<Vec<_>>(), vec![1000, 1800, 1800, 1200]);
    assert_eq!(v.checkpoints[0].ended_at_ms, None);
    let json = serde_json::to_string(&v).unwrap();
    assert!(!json.contains("pwn") && !json.contains("bad"), "{json}");
}

const DIR_VARS: [&str; 6] =
    ["CTXVIZ_STATE_DIR", "CTXVIZ_CURSOR_DIR", "CURSOR_CONFIG_DIR", "XDG_CONFIG_HOME", "CTXVIZ_GROK_DIR", "GROK_HOME"];

fn run(root: &Path, args: &[&str], stdin: Option<&str>) -> std::process::Output {
    use std::io::Write;
    let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_ctxviz"));
    cmd.args(args).env("HOME", root.join("home")).current_dir(root);
    for k in DIR_VARS {
        cmd.env_remove(k);
    }
    cmd.env("CTXVIZ_GROK_DIR", root.join("grok")).env("CTXVIZ_STATE_DIR", root.join("state")).env("CTXVIZ_NO_GIT", "1");
    cmd.stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
    let mut child = cmd.spawn().unwrap();
    let mut pipe = child.stdin.take().unwrap();
    pipe.write_all(stdin.unwrap_or("").as_bytes()).unwrap();
    drop(pipe);
    child.wait_with_output().unwrap()
}

/// Every string in `v` is free of control and bidi characters.
fn all_clean(v: &serde_json::Value) -> bool {
    match v {
        serde_json::Value::String(s) => ctxviz::text::is_clean(s),
        serde_json::Value::Array(a) => a.iter().all(all_clean),
        serde_json::Value::Object(o) => o.iter().all(|(k, v)| ctxviz::text::is_clean(k) && all_clean(v)),
        _ => true,
    }
}

#[test]
fn snapshot_with_hostile_messages_and_bad_sidecars_stays_clean() {
    let root = TempDir::new("grok-tl-snapshot");
    std::fs::create_dir_all(root.join("home")).unwrap();
    let b = grok_turns_session(&root.join("grok"));
    let hostile = "evil \u{1b}]52;c;cHdu\u{7}\u{1b}[2J\u{202e}txt.exe\u{9b}31m";
    // The messages the roots point at, with hostile text in every slot.
    for m in 1..=6u8 {
        let msg = serde_json::json!({
            "role": if m % 2 == 1 { "user" } else { "assistant" },
            "content": [{"type": "text", "text": format!("{hostile} {m}")},
                        {"type": "tool-call", "toolName": hostile, "args": {"path": hostile}}],
        });
        b.blob(&common::hex(&synthetic::message_id(m)), msg.to_string().as_bytes());
    }
    b.sidecar("usage.json", format!(r#"{{"turns":[{{"turnNumber":1,"turnId":"{hostile}"}}"#).as_bytes());
    b.sidecar("grok-compactions", hostile.as_bytes());
    b.finish();

    let out = run(&root, &["snapshot", "--chat", st::SESSION_ID, "--json", "--depth", "9"], None);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(all_clean(&v), "{v}");
    let tl: Timeline = serde_json::from_value(v["timeline"].clone()).unwrap();
    // Malformed usage.json: the root series, not a failed snapshot.
    assert_eq!(series(&tl), SEGMENTS);
    assert!(!v["tree"]["nodes"].as_array().unwrap().is_empty());

    let out = run(&root, &["snapshot", "--chat", st::SESSION_ID, "--depth", "9", "--theme", "none"], None);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.contains("evil") && ctxviz::text::is_clean(&text.replace('\n', "")), "{text:?}");
}

#[test]
fn grok_status_line_shows_the_turn_trend_from_the_cache() {
    let root = TempDir::new("grok-tl-statusline");
    std::fs::create_dir_all(root.join("home")).unwrap();
    let b = grok_turns_session(&root.join("grok"));
    b.usage_json(&st::TURNS).compactions(&[st::COMPACTION_ID]);
    b.finish();
    let payload = serde_json::json!({
        "schema_version": 1,
        "session_id": st::SESSION_ID,
        "cwd": "/",
        "model": {"id": "synthetic-grok-1", "display_name": "Synthetic Grok"},
        "context_window": {"context_window_size": 256_000, "context_tokens": 1200},
    })
    .to_string();
    let args = ["statusline", "--layout", "classic", "--theme", "none"];
    let out = run(&root, &args, Some(&payload));
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let text = String::from_utf8(out.stdout).unwrap();
    // Four turns, the third a compaction (drawn as ▼), last delta -600.
    assert!(text.contains("trend") && text.contains('▼') && text.contains("-600"), "{text}");
    // The per-session cache holds the raw roots; the next tick reuses it.
    let cache = root.join("state").join(format!("{}.json", st::SESSION_ID));
    let saved = Timeline::load(&cache).unwrap();
    assert_eq!(saved.checkpoints.len(), st::ROOTS.len());
    assert!(!saved.derived);
    let again = run(&root, &args, Some(&payload));
    assert_eq!(again.stdout, text.as_bytes());
}
