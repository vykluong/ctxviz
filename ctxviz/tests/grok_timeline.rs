//! The Grok timeline: raw roots grouped into one checkpoint per turn with
//! the `usage.json` and `grok-compactions` sidecars. Covers an ordered
//! multi-turn session with a compaction, a turn still running, missing,
//! malformed, and oversized sidecars, a session with no root usage, hostile
//! text, turns whose counts match but token sums do not, turn-number gaps,
//! repeated ids, tied end times, the cache staying raw, and the Grok status
//! line trend (an oversized cache is rebuilt; skipped only when the rebuilt
//! cache cannot be saved or read back; a hostile store too fat to cache as
//! is capped and scanned once). Every value
//! is invented (see `tests/common`). Binaries run with a temp `HOME` and
//! every dir variable removed, so the real `~/.cursor` and `~/.grok` are
//! never read or written.

mod common;

use common::{grok_turns_session, synthetic, synthetic_grok_turns as st, GrokSessionBuilder, GrokTurn, TempDir};
use ctxviz::model::timeline::{self, Timeline};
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
    turns.retain(|t| t.number <= 3);
    b.usage_json(&turns).compactions(&[st::COMPACTION_ID]);
    let v = view(&b.finish());
    assert_eq!(
        series(&v),
        vec![(Some(1), 1000, false), (Some(2), 1800, false), (Some(3), 1800, true), (None, 1200, false)]
    );
    // Only the leftover point is provisional.
    assert_eq!(v.checkpoints.iter().map(|c| c.in_progress).collect::<Vec<_>>(), vec![false, false, false, true]);

    // Two segments past the last recorded turn, one of them a compaction:
    // not what one running turn writes (it could be a shift), so the root
    // series.
    let home = TempDir::new("grok-tl-running-two");
    let b = grok_turns_session(&home);
    turns.retain(|t| t.number <= 2);
    b.usage_json(&turns).compactions(&[]);
    let v = view(&b.finish());
    assert_eq!(series(&v), SEGMENTS);
    assert!(v.checkpoints.iter().all(|c| !c.in_progress));
}

/// Turn 1 (one call) and turn 2 (two calls), then the roots of a third turn
/// that has made `calls` model calls so far: several roots per call.
fn running_turn_roots(calls: usize) -> Vec<(usize, u64)> {
    let mut roots = vec![(2, 1000), (3, 1000), (4, 1500), (5, 1500), (6, 1800), (7, 1800)];
    for k in 0..calls {
        let used = 2000 + 300 * k as u64;
        roots.extend([(8 + 2 * k, used), (9 + 2 * k, used)]);
    }
    roots
}

const TWO_TURNS: [Spec; 2] = [(1, 1, 1, 1, 1000), (2, 2, 2, 2, 3300)];

#[test]
fn a_running_turn_with_several_calls_is_one_provisional_point() {
    let cats = [("system_prompt", "System prompt", 600)];
    for calls in [2usize, 3, 6] {
        let home = TempDir::new("grok-tl-running-calls");
        let roots = running_turn_roots(calls);
        let b = common::grok_roots_session(&home, &roots, &cats);
        write_usage(&b, &TWO_TURNS, Some(2));
        b.compactions(&[]);
        let v = view(&b.finish());
        // The completed turns stay exactly aligned; the running turn is one
        // point at its newest call, not one point per call for the session.
        let newest = roots.last().unwrap();
        assert_eq!(
            series(&v),
            vec![(Some(1), 1000, false), (Some(2), 1800, false), (None, newest.1, false)],
            "{calls} calls"
        );
        let running = v.checkpoints.last().unwrap();
        assert!(running.in_progress && running.ended_at_ms.is_none());
        assert_eq!((running.message_count, running.categories.len()), (newest.0, 1));
        assert!(v.checkpoints[..2].iter().all(|c| !c.in_progress && c.ended_at_ms.is_some()));
        assert!(v.derived);
    }

    // The turn ends: its entry lands and the point becomes turn 3.
    let home = TempDir::new("grok-tl-running-landed");
    let b = common::grok_roots_session(&home, &running_turn_roots(2), &cats);
    write_usage(&b, &[TWO_TURNS[0], TWO_TURNS[1], (3, 3, 3, 2, 4300)], Some(3));
    b.compactions(&[]);
    let v = view(&b.finish());
    assert_eq!(series(&v), vec![(Some(1), 1000, false), (Some(2), 1800, false), (Some(3), 2300, false)]);
    assert!(v.checkpoints.iter().all(|c| !c.in_progress));
}

#[test]
fn a_running_turn_does_not_hide_a_real_mismatch() {
    let per_call = |roots: &[(usize, u64)]| -> Vec<(Option<u64>, u64, bool)> {
        let mut out: Vec<(Option<u64>, u64, bool)> = Vec::new();
        for &(_, used) in roots {
            if out.last().is_none_or(|l| l.1 != used) {
                out.push((None, used, false));
            }
        }
        out
    };
    let roots = running_turn_roots(2);
    // (usage.json turns, turn count): each must fall back to one point per call.
    let cases: [(&[Spec], Option<usize>); 4] = [
        // Turn 2's tokens do not equal its two calls.
        (&[(1, 1, 1, 1, 1000), (2, 2, 2, 2, 3301)], Some(2)),
        // Turn 2 claims one call of 1800: the next call's root holds 1500.
        (&[(1, 1, 1, 1, 1000), (2, 2, 2, 1, 1800)], Some(2)),
        // The session says three turns, the list has two: incomplete.
        (&TWO_TURNS, Some(3)),
        // No turn at all: several leftovers with nothing matched before them.
        (&[], Some(0)),
    ];
    for (k, (spec, count)) in cases.into_iter().enumerate() {
        let home = TempDir::new("grok-tl-running-mismatch");
        let b = common::grok_roots_session(&home, &roots, &[]);
        write_usage(&b, spec, count);
        b.compactions(&[]);
        let v = view(&b.finish());
        assert_eq!(series(&v), per_call(&roots), "case {k}");
        assert!(v.checkpoints.iter().all(|c| !c.in_progress), "case {k}");
    }
    // No usage.json: the per-call series, as before.
    let home = TempDir::new("grok-tl-running-no-usage");
    let b = common::grok_roots_session(&home, &roots, &[]);
    let v = view(&b.finish());
    assert_eq!(series(&v), per_call(&roots));
    assert!(v.checkpoints.iter().all(|c| !c.in_progress));
}

#[test]
fn snapshot_json_marks_only_the_provisional_point() {
    let root = TempDir::new("grok-tl-running-json");
    std::fs::create_dir_all(root.join("home")).unwrap();
    let b = common::grok_roots_session(&root.join("grok"), &running_turn_roots(2), &[]);
    write_usage(&b, &TWO_TURNS, Some(2));
    b.compactions(&[]);
    b.finish();
    let out = run(&root, &["snapshot", "--json", "--chat", st::SESSION_ID], None);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let cps = v["timeline"]["checkpoints"].as_array().unwrap();
    assert_eq!(cps.len(), 3, "{cps:?}");
    assert!(cps[0].get("in_progress").is_none() && cps[1].get("in_progress").is_none(), "{cps:?}");
    assert_eq!(cps[2]["in_progress"], serde_json::json!(true));
    assert!(cps[2].get("turn").is_none() && cps[2].get("ended_at_ms").is_none(), "{cps:?}");
    assert_eq!((cps[1]["turn"].as_u64(), cps[2]["used_tokens"].as_u64()), (Some(2), Some(2300)));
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
        vec![(Some(1), 1000, false), (Some(2), 1650, false), (Some(3), 1650, true), (Some(4), 1200, false)]
    );
    assert_eq!(v.checkpoints[0].ended_at_ms, Some(st::ENDED_AT_MS[0]));
    assert!(v.checkpoints.iter().all(|c| c.categories.is_empty()));
}

#[test]
fn turn_ids_and_times_are_checked_not_trusted() {
    let hostile = "\u{1b}]0;pwn\u{7}\u{202e}";
    // In file order: with one end time unusable, file order decides.
    let mut turns: Vec<GrokTurn> =
        st::TURNS.iter().map(|t| GrokTurn { id: if t.number == 1 { "bad\u{1b}[31m" } else { t.id }, ..*t }).collect();
    turns.sort_by_key(|t| t.number);
    let home = TempDir::new("grok-tl-hostile-ids");
    let b = grok_turns_session(&home);
    let mut usage = common::grok_usage_json(&turns);
    usage["turns"][0]["endedAt"] = serde_json::json!(format!("2025-01-02T03:04:05Z{hostile}"));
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
    // Additive key, Grok only: Cursor JSON stays byte-equal to the oracle.
    assert_eq!(v["source"], "grok");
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

/// A valid turn id for turn `n`.
fn tid(n: u64) -> String {
    format!("00000000-d0d0-4000-8000-{n:012}")
}

/// An `endedAt` `min` minutes after 03:00.
fn at(min: u64) -> String {
    format!("2025-01-02T{:02}:{:02}:00Z", 3 + min / 60, min % 60)
}

/// One turn: `(number, id number, minute, calls, input plus output tokens)`.
type Spec = (u64, u64, u64, u64, u64);

/// `(number, id, endedAt, calls, tokens)` entries from [`Spec`]s.
fn entries(spec: &[Spec]) -> Vec<(u64, String, String, u64, u64)> {
    spec.iter().map(|&(n, id, min, calls, total)| (n, tid(id), at(min), calls, total)).collect()
}

fn write_usage(b: &GrokSessionBuilder, spec: &[Spec], turn_count: Option<usize>) {
    b.sidecar("usage.json", common::grok_usage_entries(&entries(spec), turn_count).to_string().as_bytes());
}

/// [`st::ROOTS`] with turns as a resumed session writes them: file order,
/// numbers going on after the resume, the compaction as a zero-call turn,
/// each turn's tokens the sum of its segments (1000, 1500 + 1800, 1200).
const RESUMED: [Spec; 4] = [(1, 1, 1, 1, 1000), (2, 2, 2, 2, 3300), (3, 3, 3, 0, 0), (4, 4, 20, 1, 1200)];

#[test]
fn equal_usage_across_two_calls_falls_back() {
    let home = TempDir::new("grok-tl-equal-usage");
    // Calls 2 and 3 both report 1500, so their roots form one segment.
    let roots = [(2, 1000), (3, 1000), (4, 1500), (5, 1500), (6, 1500), (7, 1500), (8, 1800)];
    let b = common::grok_roots_session(&home, &roots, &[("system_prompt", "System prompt", 600)]);
    write_usage(&b, &[(1, 1, 1, 1, 1000), (2, 2, 2, 1, 1500), (3, 3, 3, 1, 1500), (4, 4, 4, 1, 1800)], Some(4));
    b.compactions(&[]);
    assert_eq!(series(&view(&b.finish())), vec![(None, 1000, false), (None, 1500, false), (None, 1800, false)]);
}

#[test]
fn a_resumed_session_like_the_capture_is_matched_by_order_and_id() {
    let home = TempDir::new("grok-tl-resumed");
    let b = grok_turns_session(&home);
    write_usage(&b, &RESUMED, Some(4));
    b.compactions(&[&tid(3)]);
    let v = view(&b.finish());
    let want: Vec<_> = st::SERIES.iter().map(|&(t, u, c)| (Some(t), u, c)).collect();
    assert_eq!(series(&v), want);

    // Grok rewrote turn 4's entry: the last entry for the id wins.
    let home = TempDir::new("grok-tl-resumed-rewrite");
    let b = grok_turns_session(&home);
    let mut spec = RESUMED.to_vec();
    spec.push((4, 4, 21, 1, 1200));
    write_usage(&b, &spec, Some(4));
    b.compactions(&[&tid(3)]);
    let v = view(&b.finish());
    assert_eq!(series(&v), want);
    assert_eq!(v.checkpoints[3].ended_at_ms, grok::parse_timestamp_ms(&at(21)));

    // Numbers restarting after the resume: nothing is dropped or
    // interleaved, but the list is not trusted for matching.
    let home = TempDir::new("grok-tl-resumed-renumbered");
    let b = grok_turns_session(&home);
    write_usage(&b, &[(1, 1, 1, 1, 1000), (2, 2, 2, 2, 3300), (3, 3, 3, 0, 0), (1, 4, 20, 1, 1200)], Some(4));
    b.compactions(&[&tid(3)]);
    let path = b.finish();
    let u = grok::read_usage_turns(path.parent().unwrap()).unwrap();
    assert_eq!(u.turns.iter().map(|t| t.number).collect::<Vec<_>>(), vec![1, 2, 3, 1]);
    assert!(!u.complete);
    assert_eq!(series(&view(&path)), SEGMENTS);
}

#[test]
fn a_truncated_usage_json_falls_back() {
    // Only the newest turns, with the session's turn count.
    let home = TempDir::new("grok-tl-truncated");
    let b = grok_turns_session(&home);
    write_usage(&b, &RESUMED[2..], Some(4));
    b.compactions(&[&tid(3)]);
    assert_eq!(series(&view(&b.finish())), SEGMENTS);

    // Without a turn count: the list does not start at turn 1. Turns 2..4
    // would take the first three segments and leave the last as "running",
    // each shifted by one call.
    let home = TempDir::new("grok-tl-truncated-no-count");
    let roots = [(2, 1000), (3, 1100), (4, 1200), (5, 1300)];
    let b = common::grok_roots_session(&home, &roots, &[]);
    write_usage(&b, &[(2, 2, 2, 1, 1000), (3, 3, 3, 1, 1100), (4, 4, 4, 1, 1200)], None);
    b.compactions(&[]);
    let v = view(&b.finish());
    assert_eq!(series(&v), roots.iter().map(|&(_, u)| (None, u, false)).collect::<Vec<_>>());
}

#[test]
fn a_compaction_as_the_first_turn_is_matched() {
    let home = TempDir::new("grok-tl-first-compaction");
    let roots = [(2, 1800), (3, 1800), (4, 1200), (5, 1200)];
    let b = common::grok_roots_session(&home, &roots, &[]);
    write_usage(&b, &[(1, 1, 1, 0, 0), (2, 2, 2, 1, 1200)], Some(2));
    b.compactions(&[&tid(1)]);
    assert_eq!(series(&view(&b.finish())), vec![(Some(1), 1800, true), (Some(2), 1200, false)]);
}

#[test]
fn symlinked_sidecars_are_not_followed() {
    let home = TempDir::new("grok-tl-symlink");
    let b = grok_turns_session(&home);
    let dir = b.path.parent().unwrap().to_path_buf();
    write_usage(&b, &RESUMED, Some(4));
    std::fs::rename(dir.join("usage.json"), home.join("usage.real")).unwrap();
    std::os::unix::fs::symlink(home.join("usage.real"), dir.join("usage.json")).unwrap();
    b.compactions(&[&tid(3)]);
    let path = b.finish();
    assert!(grok::read_usage_turns(&dir).is_none());
    assert_eq!(series(&view(&path)), SEGMENTS);

    // A symlinked grok-compactions is not read either.
    std::fs::remove_file(dir.join("usage.json")).unwrap();
    std::fs::rename(home.join("usage.real"), dir.join("usage.json")).unwrap();
    std::fs::rename(dir.join("grok-compactions"), home.join("compactions.real")).unwrap();
    std::os::unix::fs::symlink(home.join("compactions.real"), dir.join("grok-compactions")).unwrap();
    assert!(grok::read_compactions(&dir).is_none());
    assert_eq!(series(&view(&path)), SEGMENTS);
}

/// Categories with long ids, so each cached checkpoint is a few KiB.
fn fat_categories() -> Vec<(String, String, u64)> {
    (0..40).map(|i| (format!("category_{i:02}_{}", "x".repeat(60)), String::new(), 10 + i)).collect()
}

#[test]
fn a_cache_that_would_pass_the_cap_is_collapsed_and_stays_incremental() {
    let home = TempDir::new("grok-tl-cache-cap");
    let cats = fat_categories();
    let cats: Vec<(&str, &str, u64)> = cats.iter().map(|(a, b, t)| (a.as_str(), b.as_str(), *t)).collect();
    // 120 one-call turns, three roots each.
    let calls = 120u64;
    let roots: Vec<(usize, u64)> =
        (0..calls).flat_map(|k| (0..3).map(move |r| (3 * k as usize + 2 + r, 1000 + 10 * k))).collect();
    let b = common::grok_roots_session(&home, &roots, &cats);
    let spec: Vec<Spec> = (1..=calls).map(|n| (n, n, n, 1, 1000 + 10 * (n - 1))).collect();
    write_usage(&b, &spec, Some(calls as usize));
    b.compactions(&[]);
    let path = b.finish();
    let store = GrokStore::open(&path).unwrap();
    let full = Timeline::scan(&store).unwrap();
    assert!(serde_json::to_vec(&full).unwrap().len() as u64 > ctxviz::session::MAX_STATE_BYTES);

    let cache = home.join("cache.json");
    let t = Timeline::load_or_scan_at(&store, &cache).unwrap();
    assert!(std::fs::metadata(&cache).unwrap().len() <= ctxviz::session::MAX_STATE_BYTES);
    assert!(!t.trimmed && t.checkpoints.len() < full.checkpoints.len());
    // The view is the same as from the full scan: one point per turn.
    assert_eq!(t.clone().view(&store), full.clone().view(&store));
    assert_eq!(t.clone().view(&store).checkpoints.len(), calls as usize);
    // The next tick loads the cache instead of rescanning.
    assert_eq!(Timeline::load(&cache).as_ref(), Some(&t));
    assert_eq!(Timeline::load_or_scan_at(&store, &cache).unwrap(), t);
}

#[test]
fn a_cache_still_too_large_keeps_the_newest_checkpoints() {
    let home = TempDir::new("grok-tl-cache-trim");
    let cats = fat_categories();
    let cats: Vec<(&str, &str, u64)> = cats.iter().map(|(a, b, t)| (a.as_str(), b.as_str(), *t)).collect();
    // 400 calls with one root each: nothing to collapse.
    let roots: Vec<(usize, u64)> = (0..400u64).map(|k| (k as usize + 2, 1000 + 10 * k)).collect();
    let b = common::grok_roots_session(&home, &roots, &cats);
    let spec: Vec<Spec> = (1..=400).map(|n| (n, n, n, 1, 1000 + 10 * (n - 1))).collect();
    write_usage(&b, &spec, Some(400));
    b.compactions(&[]);
    let path = b.finish();
    let store = GrokStore::open(&path).unwrap();

    let cache = home.join("cache.json");
    let t = Timeline::load_or_scan_at(&store, &cache).unwrap();
    assert!(std::fs::metadata(&cache).unwrap().len() <= ctxviz::session::MAX_STATE_BYTES);
    assert!(t.trimmed && t.checkpoints.len() < roots.len());
    assert_eq!(t.checkpoints.last().unwrap().used_tokens, 1000 + 10 * 399);
    assert_eq!(t.last_rowid, Timeline::scan(&store).unwrap().last_rowid);
    // A trimmed series is not matched to turns.
    let v = t.clone().view(&store);
    assert!(v.checkpoints.iter().all(|c| c.turn.is_none()));
    assert_eq!(Timeline::load_or_scan_at(&store, &cache).unwrap(), t);
}

#[test]
fn a_hostile_store_is_scanned_once_and_its_cache_reused() {
    let home = TempDir::new("grok-tl-hostile-fat");
    // Many long category ids per root: the newest checkpoints alone would
    // pass the cache cap as they are.
    let cats: Vec<(String, String, u64)> =
        (0..600).map(|i| (format!("c{i:03}_{}", "z".repeat(300)), String::new(), i + 1)).collect();
    let cats: Vec<(&str, &str, u64)> = cats.iter().map(|(a, b, t)| (a.as_str(), b.as_str(), *t)).collect();
    let roots: Vec<(usize, u64)> = (0..12u64).map(|k| (k as usize + 2, 1000 + 10 * k)).collect();
    let store = GrokStore::open(common::grok_roots_session(&home, &roots, &cats).finish()).unwrap();
    let full = Timeline::scan(&store).unwrap();
    let tail = &full.checkpoints[full.checkpoints.len() - 8..];
    assert!(serde_json::to_vec(tail).unwrap().len() as u64 > ctxviz::session::MAX_STATE_BYTES);

    let cache = home.join("cache.json");
    let before = timeline::full_scans();
    let t = Timeline::load_or_scan_cached_at(&store, &cache).unwrap().expect("trend");
    assert_eq!(timeline::full_scans(), before + 1);
    assert!(std::fs::metadata(&cache).unwrap().len() <= ctxviz::session::MAX_STATE_BYTES);
    assert_eq!(Timeline::load(&cache).as_ref(), Some(&t));
    assert_eq!(t.checkpoints.len(), roots.len());
    assert_eq!(t.checkpoints.last().unwrap().used_tokens, 1000 + 10 * 11);
    assert!(t.checkpoints.iter().all(|c| c.categories.len() < cats.len()));
    // Later ticks load the saved cache: no further scan, nothing rewritten.
    let mtime = std::fs::metadata(&cache).unwrap().modified().unwrap();
    for _ in 0..3 {
        assert_eq!(Timeline::load_or_scan_cached_at(&store, &cache).unwrap().as_ref(), Some(&t));
    }
    assert_eq!(timeline::full_scans(), before + 1);
    assert_eq!(std::fs::metadata(&cache).unwrap().modified().unwrap(), mtime);
}

/// [`run`] without `CTXVIZ_GROK_DIR` or `CTXVIZ_STATE_DIR` unless given.
fn run_with(root: &Path, envs: &[(&str, &Path)], stdin: &str) -> std::process::Output {
    use std::io::Write;
    let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_ctxviz"));
    cmd.args(["statusline", "--layout", "classic", "--theme", "none"]);
    cmd.env("HOME", root.join("home")).current_dir(root).env("CTXVIZ_NO_GIT", "1");
    for k in DIR_VARS {
        cmd.env_remove(k);
    }
    for (k, v) in envs {
        cmd.env(k, v);
    }
    cmd.stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
    let mut child = cmd.spawn().unwrap();
    child.stdin.take().unwrap().write_all(stdin.as_bytes()).unwrap();
    child.wait_with_output().unwrap()
}

fn grok_payload() -> String {
    serde_json::json!({
        "schema_version": 1,
        "session_id": st::SESSION_ID,
        "cwd": "/",
        "model": {"id": "synthetic-grok-1", "display_name": "Synthetic Grok"},
        "context_window": {"context_window_size": 256_000, "context_tokens": 1200},
    })
    .to_string()
}

#[test]
fn a_grok_only_home_keeps_state_in_the_grok_home() {
    let root = TempDir::new("grok-tl-state-dir");
    let home = root.join("home");
    let b = grok_turns_session(&home.join(".grok"));
    b.usage_json(&st::TURNS).compactions(&[st::COMPACTION_ID]);
    b.finish();
    let out = run_with(&root, &[], &grok_payload());
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(String::from_utf8_lossy(&out.stdout).contains("trend"));
    let state = home.join(".grok/ctxviz");
    assert!(state.join(format!("{}.json", st::SESSION_ID)).is_file());
    assert!(state.join("current.json").is_file());
    assert!(!home.join(".cursor").exists(), "created ~/.cursor");

    // XDG_CONFIG_HOME alone is not a Cursor setting: its missing cursor dir
    // is not used or created.
    std::fs::remove_dir_all(&state).unwrap();
    let xdg = root.join("xdg");
    let out = run_with(&root, &[("XDG_CONFIG_HOME", &xdg)], &grok_payload());
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(state.join(format!("{}.json", st::SESSION_ID)).is_file());
    assert!(!xdg.exists(), "created the XDG cursor dir");

    // CTXVIZ_STATE_DIR still wins.
    std::fs::remove_dir_all(&state).unwrap();
    let explicit = root.join("state");
    let out = run_with(&root, &[("CTXVIZ_STATE_DIR", &explicit)], &grok_payload());
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(explicit.join(format!("{}.json", st::SESSION_ID)).is_file());
    assert!(!state.exists() && !home.join(".cursor").exists());
}

#[test]
fn a_grok_status_line_with_xdg_mirrors_current_json() {
    // The status line's environment has an XDG_CONFIG_HOME with a cursor dir,
    // so its state dir is under it. A reader without the variable cannot know
    // that dir, so current.json is also written where that reader looks.
    let root = TempDir::new("grok-tl-xdg-mirror");
    let home = root.join("home");
    let b = grok_turns_session(&home.join(".grok"));
    b.usage_json(&st::TURNS).compactions(&[st::COMPACTION_ID]);
    b.finish();
    let xdg = root.join("xdg");
    std::fs::create_dir_all(xdg.join("cursor")).unwrap();
    let out = run_with(&root, &[("XDG_CONFIG_HOME", &xdg)], &grok_payload());
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let state = xdg.join("cursor/ctxviz");
    let mirror = home.join(".grok/ctxviz");
    let written = std::fs::read(state.join("current.json")).unwrap();
    assert_eq!(std::fs::read(mirror.join("current.json")).unwrap(), written);
    // Only current.json is mirrored, with the usual modes; ~/.cursor is not created.
    use std::os::unix::fs::PermissionsExt;
    let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!((mode(&mirror), mode(&mirror.join("current.json"))), (0o700, 0o600));
    assert_eq!(std::fs::read_dir(&mirror).unwrap().count(), 1);
    assert!(state.join(format!("{}.json", st::SESSION_ID)).is_file());
    assert!(!home.join(".cursor").exists(), "created ~/.cursor");

    // A reader without XDG_CONFIG_HOME (a Kitty-launched `open`) finds the
    // session; so does one that has it.
    for envs in [&[][..], &[("XDG_CONFIG_HOME", xdg.as_path())][..]] {
        let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_ctxviz"));
        cmd.arg("open").env("HOME", &home).env("KITTY_LISTEN_ON", "unix:/nonexistent/ctxviz-test.sock");
        for k in DIR_VARS {
            cmd.env_remove(k);
        }
        cmd.env_remove("KITTY_WINDOW_ID").envs(envs.iter().copied());
        let out = cmd.output().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        // Past current.json: the failure is the fake Kitty socket.
        assert!(!stderr.contains("no current session"), "{stderr}");
        assert!(stderr.contains("kitten") || stderr.contains("Kitty") || stderr.contains("kitty"), "{stderr}");
    }

    // With ~/.cursor on disk the mirror goes there instead.
    std::fs::create_dir_all(home.join(".cursor")).unwrap();
    std::fs::remove_dir_all(&mirror).unwrap();
    let out = run_with(&root, &[("XDG_CONFIG_HOME", &xdg)], &grok_payload());
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(home.join(".cursor/ctxviz/current.json").is_file());
    assert!(!mirror.exists());
}

#[test]
fn a_grok_status_line_with_a_cursor_dir_variable_mirrors_current_json() {
    // The shell profile exports CTXVIZ_CURSOR_DIR (or CURSOR_CONFIG_DIR), so
    // the status line's state dir is under that dir. A `kitty.conf` background
    // launch of `open` sees neither variable and would follow the old
    // current.json in ~/.cursor/ctxviz, so the Grok session replaces it.
    for var in ["CTXVIZ_CURSOR_DIR", "CURSOR_CONFIG_DIR"] {
        let root = TempDir::new("grok-tl-var-mirror");
        let home = root.join("home");
        let b = grok_turns_session(&home.join(".grok"));
        b.usage_json(&st::TURNS).compactions(&[st::COMPACTION_ID]);
        b.finish();
        let mirror = home.join(".cursor/ctxviz");
        std::fs::create_dir_all(&mirror).unwrap();
        let stale = serde_json::json!({"session_id": "old-cursor-chat", "kitty_window_id": "2", "ts": 1});
        std::fs::write(mirror.join("current.json"), stale.to_string()).unwrap();
        let cli = root.join("cursor-cli/.cursor");
        let out = run_with(&root, &[(var, &cli)], &grok_payload());
        assert!(out.status.success(), "{var}: {}", String::from_utf8_lossy(&out.stderr));
        let written = std::fs::read(cli.join("ctxviz/current.json")).unwrap();
        assert!(String::from_utf8_lossy(&written).contains(st::SESSION_ID), "{var}");
        assert_eq!(std::fs::read(mirror.join("current.json")).unwrap(), written, "{var}");
        // Only current.json is mirrored; the other state files stay put.
        assert!(cli.join(format!("ctxviz/{}.json", st::SESSION_ID)).is_file(), "{var}");
        assert_eq!(std::fs::read_dir(&mirror).unwrap().count(), 1, "{var}");

        // CTXVIZ_STATE_DIR is absolute: nothing is mirrored.
        std::fs::write(mirror.join("current.json"), stale.to_string()).unwrap();
        let state = root.join("state");
        let out = run_with(&root, &[(var, &cli), ("CTXVIZ_STATE_DIR", &state)], &grok_payload());
        assert!(out.status.success(), "{var}: {}", String::from_utf8_lossy(&out.stderr));
        assert!(state.join("current.json").is_file(), "{var}");
        assert_eq!(std::fs::read(mirror.join("current.json")).unwrap(), stale.to_string().into_bytes(), "{var}");
    }
}

#[test]
fn a_read_only_state_dir_skips_the_trend() {
    use std::os::unix::fs::PermissionsExt;
    let root = TempDir::new("grok-tl-read-only");
    std::fs::create_dir_all(root.join("home")).unwrap();
    let b = grok_turns_session(&root.join("grok"));
    b.usage_json(&st::TURNS).compactions(&[st::COMPACTION_ID]);
    b.finish();
    let state = root.join("state");
    std::fs::create_dir(&state).unwrap();
    std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o500)).unwrap();
    if ctxviz::session::dir_writable(&state) {
        // Running as root: permissions do not apply.
        std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o700)).unwrap();
        return;
    }
    let grok = root.join("grok");
    let out = run_with(&root, &[("CTXVIZ_GROK_DIR", &grok), ("CTXVIZ_STATE_DIR", &state)], &grok_payload());
    std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(!text.contains("trend") && !text.trim().is_empty(), "{text}");
    assert_eq!(std::fs::read_dir(&state).unwrap().count(), 0);
}

#[test]
fn an_oversized_cache_is_replaced_and_the_trend_recovers() {
    let root = TempDir::new("grok-tl-oversized-cache");
    std::fs::create_dir_all(root.join("home")).unwrap();
    let b = grok_turns_session(&root.join("grok"));
    b.usage_json(&st::TURNS).compactions(&[st::COMPACTION_ID]);
    b.finish();
    // A cache over the cap (an old or fat one) cannot be read back: the tick
    // rebuilds a bounded cache in its place and shows the trend.
    let state = root.join("state");
    std::fs::create_dir(&state).unwrap();
    let cache = state.join(format!("{}.json", st::SESSION_ID));
    std::fs::write(&cache, vec![b' '; ctxviz::session::MAX_STATE_BYTES as usize + 1]).unwrap();
    let grok = root.join("grok");
    let envs = [("CTXVIZ_GROK_DIR", grok.as_path()), ("CTXVIZ_STATE_DIR", state.as_path())];
    let out = run_with(&root, &envs, &grok_payload());
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(String::from_utf8_lossy(&out.stdout).contains("trend"));
    assert!(std::fs::metadata(&cache).unwrap().len() <= ctxviz::session::MAX_STATE_BYTES);
    let saved = Timeline::load(&cache).expect("the rebuilt cache reads back");
    // The next tick extends the saved cache.
    let out = run_with(&root, &envs, &grok_payload());
    assert!(String::from_utf8_lossy(&out.stdout).contains("trend"));
    assert_eq!(Timeline::load(&cache), Some(saved));
}

#[test]
fn a_grok_cache_that_cannot_be_saved_or_read_back_skips_the_trend() {
    let home = TempDir::new("grok-tl-unsaveable");
    let b = grok_turns_session(&home);
    b.usage_json(&st::TURNS).compactions(&[st::COMPACTION_ID]);
    let store = GrokStore::open(b.finish()).unwrap();
    let state = TempDir::new("grok-tl-unsaveable-state");

    // Unreadable (a directory in its place) and cannot be replaced.
    let dir = state.join("dir.json");
    std::fs::create_dir(&dir).unwrap();
    assert_eq!(Timeline::load_or_scan_cached_at(&store, &dir).unwrap(), None);
    assert!(dir.is_dir());

    // Unreadable (not JSON) but replaceable: rebuilt and shown.
    let junk = state.join("junk.json");
    std::fs::write(&junk, b"not json").unwrap();
    let t = Timeline::load_or_scan_cached_at(&store, &junk).unwrap().expect("trend");
    assert_eq!(Timeline::load(&junk), Some(t));
}

#[test]
fn equal_usage_that_cancels_out_in_the_counts_falls_back() {
    let home = TempDir::new("grok-tl-cancel-out");
    // Turn 1: two calls of 1000 (one merged segment). Turn 2: one call of
    // 1100. Turn 3, still running: 1200. Counts alone (2 + 1 turns against
    // three segments) would match with every turn shifted by one call.
    let roots = [(2, 1000), (3, 1000), (4, 1000), (5, 1000), (6, 1100), (7, 1100), (8, 1200)];
    let b = common::grok_roots_session(&home, &roots, &[]);
    write_usage(&b, &[(1, 1, 1, 2, 2000), (2, 2, 2, 1, 1100)], Some(2));
    b.compactions(&[]);
    assert_eq!(series(&view(&b.finish())), vec![(None, 1000, false), (None, 1100, false), (None, 1200, false)]);

    // The same counts with sums that agree are matched.
    let home = TempDir::new("grok-tl-cancel-out-control");
    let roots = [(2, 1000), (3, 1050), (4, 1100), (5, 1200)];
    let b = common::grok_roots_session(&home, &roots, &[]);
    write_usage(&b, &[(1, 1, 1, 2, 2050), (2, 2, 2, 1, 1100)], Some(2));
    b.compactions(&[]);
    assert_eq!(series(&view(&b.finish())), vec![(Some(1), 1050, false), (Some(2), 1100, false), (None, 1200, false)]);
}

#[test]
fn a_turn_number_gap_without_a_turn_count_falls_back() {
    let home = TempDir::new("grok-tl-number-gap");
    let roots = [(2, 1000), (3, 1100), (4, 1200), (5, 1300)];
    let b = common::grok_roots_session(&home, &roots, &[]);
    // Turn 3 is missing; the sums alone would accept turn 4 on 1200 and take
    // 1300 as a running turn.
    write_usage(&b, &[(1, 1, 1, 1, 1000), (2, 2, 2, 1, 1100), (4, 4, 4, 1, 1200)], None);
    b.compactions(&[]);
    let path = b.finish();
    assert!(!grok::read_usage_turns(path.parent().unwrap()).unwrap().complete);
    assert_eq!(series(&view(&path)), roots.iter().map(|&(_, u)| (None, u, false)).collect::<Vec<_>>());
}

#[test]
fn tied_end_times_keep_file_order() {
    let numbers = |spec: &[Spec]| {
        let home = TempDir::new("grok-tl-tied");
        let b = common::grok_roots_session(&home, &[(2, 1000), (3, 1100)], &[]);
        write_usage(&b, spec, None);
        let u = grok::read_usage_turns(b.finish().parent().unwrap()).unwrap();
        (u.turns.iter().map(|t| t.number).collect::<Vec<_>>(), u.complete)
    };
    assert_eq!(numbers(&[(1, 1, 5, 1, 1000), (2, 2, 5, 1, 1100)]), (vec![1, 2], true));
    // A tie is not reordered by number: out of order in the file, untrusted.
    assert_eq!(numbers(&[(2, 2, 5, 1, 1100), (1, 1, 5, 1, 1000)]), (vec![2, 1], false));
}

#[test]
fn a_turn_id_reused_by_a_later_number_falls_back() {
    let home = TempDir::new("grok-tl-dup-id");
    let roots = [(2, 1000), (3, 1100), (4, 1200)];
    let b = common::grok_roots_session(&home, &roots, &[]);
    // Turn 3 carries turn 2's id: the last entry wins, leaving 1, 3.
    write_usage(&b, &[(1, 1, 1, 1, 1000), (2, 2, 2, 1, 1100), (3, 2, 3, 1, 1200)], None);
    b.compactions(&[]);
    let path = b.finish();
    let u = grok::read_usage_turns(path.parent().unwrap()).unwrap();
    assert_eq!((u.turns.iter().map(|t| t.number).collect::<Vec<_>>(), u.complete), (vec![1, 3], false));
    assert_eq!(series(&view(&path)), roots.iter().map(|&(_, u)| (None, u, false)).collect::<Vec<_>>());
}

#[test]
fn zero_turns_match_only_a_single_running_segment() {
    let home = TempDir::new("grok-tl-zero-turns");
    let b = common::grok_roots_session(&home, &[(2, 1000), (3, 1000)], &[]);
    write_usage(&b, &[], Some(0));
    let path = b.finish();
    let u = grok::read_usage_turns(path.parent().unwrap()).unwrap();
    assert!(u.turns.is_empty() && u.complete);
    assert_eq!(series(&view(&path)), vec![(None, 1000, false)]);

    let home = TempDir::new("grok-tl-zero-turns-two");
    let b = common::grok_roots_session(&home, &[(2, 1000), (3, 1100)], &[]);
    write_usage(&b, &[], Some(0));
    assert_eq!(series(&view(&b.finish())), vec![(None, 1000, false), (None, 1100, false)]);
}

#[test]
fn read_compactions_keeps_the_newest_ids() {
    let home = TempDir::new("grok-tl-compactions-cap");
    let b = common::grok_roots_session(&home, &[(2, 1000)], &[]);
    let extra = 5;
    let ids: Vec<String> = (0..grok::MAX_TURNS + extra).map(|n| format!("c{n}")).collect();
    let refs: Vec<&str> = ids.iter().map(String::as_str).collect();
    b.compactions(&refs);
    let got = grok::read_compactions(b.finish().parent().unwrap()).unwrap();
    assert_eq!(got.len(), grok::MAX_TURNS);
    assert!(ids[..extra].iter().all(|id| !got.contains(id)));
    assert!(ids[extra..].iter().all(|id| got.contains(id)));
}
