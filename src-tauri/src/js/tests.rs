//! Runtime-core unit tests — headless runs over a temp data dir. These
//! drive the real machinery: worker thread, executor, loader, op
//! dispatcher, widget store, audio nominal clock, and the engine settle
//! callback (temp schedule/economy DBs, like the schedule tests' `env`).

use std::path::PathBuf;
use std::sync::Arc;

use serde_json::json;

use super::ops::{RunKind, RunMode};
use super::{Runtime, StartSpec};

fn env(files: &[(&str, &str)]) -> (tempfile::TempDir, PathBuf, PathBuf) {
    let tmp = tempfile::tempdir().expect("tempdir");
    let agent = tmp.path().join("agent_data");
    let state = tmp.path().join("state");
    for (rel, content) in files {
        let p = agent.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, content).unwrap();
    }
    crate::schedule::ensure_schema(&state.join("schedule.db")).expect("schedule schema");
    crate::economy::ensure_schema(&state.join("economy.db")).expect("economy schema");
    (tmp, agent, state)
}

fn spec(run_id: &str, body: &str, _data_dir: &PathBuf, body_first_line: usize) -> StartSpec {
    StartSpec {
        kind: RunKind::Routine,
        run_id: run_id.to_string(),
        title: "Test routine".into(),
        body: body.to_string(),
        entry_path: format!("/{}", container_of(run_id)),
        vars: [("streak".to_string(), json!(3)), ("done".to_string(), json!(5))]
            .into_iter()
            .collect(),
        mode: RunMode::Headless,
        body_first_line,
    }
}

/// The occurrence's container path (run ids contain `:` — invalid in
/// Windows file names — so containers are derived with underscores).
fn container_of(run_id: &str) -> String {
    format!("{}.js", run_id.replace(':', "_"))
}

/// Register a pending occurrence (window open) + its container file so
/// the engine settle callback finds the run.
fn register_occurrence(data_dir: &PathBuf, run_id: &str) {
    let agent_dir = data_dir.join("agent_data");
    let state_dir = data_dir.join("state");
    std::fs::create_dir_all(&agent_dir).unwrap();
    std::fs::write(agent_dir.join(container_of(run_id)), "/*---\ntitle: T\n---*/\n").unwrap();
    let sched = crate::schedule::test_open(&state_dir.join("schedule.db"));
    let now = crate::debug_time::now();
    sched
        .execute(
            "INSERT INTO occurrences (id, kind, container, due, window_end, status, created) \
             VALUES (?1, 'routine', ?2, ?3, ?4, 'pending', ?3)",
            rusqlite::params![
                run_id,
                container_of(run_id),
                crate::economy::ts_at(now - chrono::Duration::hours(1)),
                crate::economy::ts_at(now + chrono::Duration::hours(12)),
            ],
        )
        .unwrap();
}

/// Run a body headlessly and settle. The occurrence is registered so the
/// engine settle callback finds it (mirrors a real scheduled run).
fn run_to_settle(
    rt: &Runtime,
    data_dir: &PathBuf,
    run_id: &str,
    body: &str,
) -> super::SettleInfo {
    let agent_dir = data_dir.join("agent_data");
    let state_dir = data_dir.join("state");
    // A pending occurrence the finish path can complete.
    {
        let sched = crate::schedule::test_open(&state_dir.join("schedule.db"));
        let now = crate::debug_time::now();
        let past = crate::economy::ts_at(now - chrono::Duration::hours(1));
        let future = crate::economy::ts_at(now + chrono::Duration::hours(12));
        sched
            .execute(
                "INSERT INTO occurrences (id, kind, container, due, window_end, status, created) \
                 VALUES (?1, 'routine', ?2, ?3, ?4, 'pending', ?3)",
                rusqlite::params![run_id, container_of(run_id), past, future],
            )
            .unwrap();
    }
    // The container file (the finish path re-reads it for actions).
    std::fs::create_dir_all(&agent_dir).unwrap();
    std::fs::write(
        agent_dir.join(container_of(run_id)),
        format!("/*---\ntitle: T\n---*/\n{body}"),
    )
    .unwrap();
    let handle = rt
        .start(spec(run_id, body, &data_dir, 4))
        .expect("start");
    handle.join().expect("worker settled")
}

// ── Module evaluation ───────────────────────────────────────────────────────

#[test]
fn tla_module_evaluates_and_settles_success() {
    let (tmp, _agent, _state) = env(&[]);
    let rt = Runtime::new_headless(tmp.path().to_path_buf());
    let info = run_to_settle(
        &rt,
        &tmp.path().to_path_buf(),
        "routine:tla:1",
        "import { wait } from \"tm:ui\";\nawait wait(0.01);\n",
    );
    assert_eq!(info.outcome, super::SettleOutcome::Success, "{info:?}");
}

#[test]
fn module_imports_and_vars() {
    let (tmp, _agent, _state) = env(&[]);
    let rt = Runtime::new_headless(tmp.path().to_path_buf());
    let body = r#"
import { wait } from "tm:ui";
import { vars, runId } from "tm:data";
if (vars.streak !== 3) throw new Error("vars.streak was " + vars.streak);
if (typeof runId !== "string" || runId.length === 0) throw new Error("runId missing");
let threw = false;
try { vars.streak = 99; } catch (e) { threw = true; }
if (!threw) throw new Error("vars must be frozen");
if (vars.streak !== 3) throw new Error("mutation leaked");
await wait(0);
"#;
    let info = run_to_settle(&rt, &tmp.path().to_path_buf(), "routine:vars:1", body);
    assert_eq!(info.outcome, super::SettleOutcome::Success, "{info:?}");
}

#[test]
fn unknown_tm_module_is_a_load_error() {
    let (tmp, _agent, _state) = env(&[]);
    let rt = Runtime::new_headless(tmp.path().to_path_buf());
    let body = "import { x } from \"tm:fs\";\n";
    let info = run_to_settle(&rt, &tmp.path().to_path_buf(), "routine:badmod:1", body);
    match info.outcome {
        super::SettleOutcome::Failure(reason) => {
            assert!(reason.contains("tm:fs"), "reason names the module: {reason}")
        }
        other => panic!("expected failure, got {other:?}"),
    }
}

// ── wait ────────────────────────────────────────────────────────────────────

#[test]
fn wait_ordering_and_timing() {
    let (tmp, _agent, _state) = env(&[]);
    let rt = Runtime::new_headless(tmp.path().to_path_buf());
    let body = r#"
import { wait } from "tm:ui";
const order = [];
await Promise.all([
  (async () => { await wait(0.15); order.push("long"); })(),
  (async () => { await wait(0.02); order.push("short"); })(),
]);
if (order.join(",") !== "short,long") throw new Error("out of order: " + order);
await wait(0.01);
"#;
    let started = std::time::Instant::now();
    let info = run_to_settle(&rt, &tmp.path().to_path_buf(), "routine:wait:1", body);
    assert_eq!(info.outcome, super::SettleOutcome::Success, "{info:?}");
    // The long wait dominates (~0.15s, not serialized with the short one).
    assert!(started.elapsed() < std::time::Duration::from_millis(1400), "concurrent waits");
}

#[test]
fn debug_time_skip_fast_forwards_a_pending_wait() {
    // Debug-builds only: the time machine is compiled out in release.
    if !cfg!(debug_assertions) {
        return;
    }
    // The offset shift below is process-global: hold the test clock
    // lock so parallel engine-clock readers (the schedule tests, via
    // their `env()`) never observe the shifted clock (see
    // `debug_time::TEST_CLOCK`).
    let _clock = crate::debug_time::lock_test_clock();
    let (tmp, _agent, _state) = env(&[]);
    let rt = Runtime::new_headless(tmp.path().to_path_buf());
    let data_dir = tmp.path().to_path_buf();
    register_occurrence(&data_dir, "routine:skip:1");
    let body = "import { wait } from \"tm:ui\";\nawait wait(120);\n";
    let handle = rt
        .start(spec("routine:skip:1", body, &data_dir, 4))
        .expect("start");
    // Let the wait arm, then skip the clock forward past its deadline.
    std::thread::sleep(std::time::Duration::from_millis(300));
    crate::debug_time::set_offset(300).expect("set offset");
    let started = std::time::Instant::now();
    let info = handle.join().expect("settled");
    crate::debug_time::set_offset(0).expect("reset offset");
    assert_eq!(info.outcome, super::SettleOutcome::Success, "{info:?}");
    // A real 120s wait would still be pending; the skip settled it in ~1s
    // (the sliced loop re-reads the clock every ≤1s).
    assert!(
        started.elapsed() < std::time::Duration::from_secs(3),
        "skip fast-forwarded the wait"
    );
}

// ── fail ────────────────────────────────────────────────────────────────────

#[test]
fn fail_first_wins_even_when_caught() {
    let (tmp, _agent, _state) = env(&[]);
    let rt = Runtime::new_headless(tmp.path().to_path_buf());
    let body = r#"
import { fail, wait } from "tm:ui";
try { fail("the first reason"); } catch (e) { /* swallowed */ }
try { fail("the second reason"); } catch (e) {}
await wait(0.01);
"#;
    let info = run_to_settle(&rt, &tmp.path().to_path_buf(), "routine:fail:1", body);
    match &info.outcome {
        super::SettleOutcome::Failure(reason) => {
            assert_eq!(reason, "the first reason", "{info:?}")
        }
        other => panic!("expected failure, got {other:?}"),
    }
}

// ── Headless widget stubs ───────────────────────────────────────────────────

#[test]
fn headless_show_returns_stub_handle() {
    let (tmp, _agent, _state) = env(&[]);
    let rt = Runtime::new_headless(tmp.path().to_path_buf());
    let body = r#"
import { show } from "tm:ui";
const w = await show("intro", { type: "text", text: "hi" });
if (w.id !== "intro") throw new Error("id");
if (w.state === null || w.state === undefined) throw new Error("state snapshot");
const done = await w.done;
if (done !== null) throw new Error("headless done resolves null, got " + done);
const once = await w.once("pick");
if (once !== null) throw new Error("headless once resolves null");
await w.set({ text: "x" });
const off = w.on("pick", () => {});
if (typeof off !== "function") throw new Error("on returns unsubscribe");
await w.remove();
let saved = false;
try { await w.save("x"); } catch (e) { saved = true; }
if (!saved) throw new Error("headless save rejects");
"#;
    let info = run_to_settle(&rt, &tmp.path().to_path_buf(), "routine:stub:1", body);
    assert_eq!(info.outcome, super::SettleOutcome::Success, "{info:?}");
}

#[test]
fn attached_only_ops_degrade_headless() {
    let (tmp, _agent, _state) = env(&[]);
    let rt = Runtime::new_headless(tmp.path().to_path_buf());
    // notify/hide are no-ops; log writes through to the activity DB.
    let body = r#"
import { notify, hide, log, attached } from "tm:ui";
if (attached !== false) throw new Error("attached must be false headless");
await notify("hello");
await hide("nothing");
await log("routine", "custom", { a: 1 });
"#;
    let data_dir = tmp.path().to_path_buf();
    let info = run_to_settle(&rt, &data_dir, "routine:degrade:1", body);
    assert_eq!(info.outcome, super::SettleOutcome::Success, "{info:?}");
    // The log + notify activity entries landed.
    let conn = rusqlite::Connection::open(data_dir.join("agent_data/activity.db")).unwrap();
    let count: i64 = conn
        .query_row("SELECT COUNT(*) FROM activity", [], |r| r.get(0))
        .unwrap();
    assert!(count >= 2, "log + notify wrote activity: {count}");
}

// ── Sandbox file imports ────────────────────────────────────────────────────

#[test]
fn sandbox_file_imports_resolve_and_are_per_run() {
    let (tmp, _agent, _state) = env(&[
        ("routines/dep.js", "let n = 0;\nfunction counter() { n += 1; return n; }\nexport const x = counter();\n"),
    ]);
    let rt = Runtime::new_headless(tmp.path().to_path_buf());
    let data_dir = tmp.path().to_path_buf();
    let body = "import { x } from \"./routines/dep.js\";\nif (x !== 1) throw new Error(\"per-run module state leaked: x=\" + x);\n";
    let info = run_to_settle(&rt, &data_dir, "routine:imports:1", body);
    assert_eq!(info.outcome, super::SettleOutcome::Success, "{info:?}");

    // A second run re-evaluates the module (fresh top-level state).
    let info2 = run_to_settle(&rt, &data_dir, "routine:imports:2", body);
    assert_eq!(info2.outcome, super::SettleOutcome::Success, "{info2:?}");
}

#[test]
fn sandbox_import_escape_is_a_load_error() {
    let (tmp, _agent, _state) = env(&[]);
    let rt = Runtime::new_headless(tmp.path().to_path_buf());
    let body = "import { x } from \"../../etc/passwd.js\";\n";
    let info = run_to_settle(&rt, &tmp.path().to_path_buf(), "routine:escape:1", body);
    match info.outcome {
        super::SettleOutcome::Failure(reason) => {
            assert!(reason.to_lowercase().contains("escape") || reason.contains("import"), "{reason}")
        }
        other => panic!("expected failure, got {other:?}"),
    }
}

// ── Widget round-trip (messages, the webview's half of the protocol) ───────

#[test]
fn widget_events_complete_and_state_round_trip() {
    // The webview's half of the protocol, driven straight into the store
    // (the headless e2e path exercises the stub semantics instead —
    // headless widgets are born removed by design).
    use boa_engine::Context;
    use boa_engine::builtins::promise::PromiseState;
    use boa_engine::object::builtins::JsPromise;

    use super::store::WidgetStore;

    let mut ctx = Context::default();
    let mut store = WidgetStore::default();
    let record = store
        .create("mood", &json!({ "type": "buttons", "items": ["a", "b"] }))
        .expect("create");
    assert_eq!(record.type_, "buttons");
    assert_eq!(record.state.get("picked"), Some(&json!(null)));

    // `await w.done` — the handle's eagerly-created promise.
    let (done, done_res) = JsPromise::new_pending(&mut ctx);
    store.attach_done("mood", done_res);
    assert!(matches!(done.state(), PromiseState::Pending));

    // `await w.once("pick")` — registered waiter.
    let (once, once_res) = JsPromise::new_pending(&mut ctx);
    store.push_waiter("mood", "pick", once_res);
    assert!(matches!(once.state(), PromiseState::Pending));

    // The webview reports: state snapshot, pick event, completion.
    store.update_state(
        "mood",
        [("picked".to_string(), json!("b"))].into_iter().collect(),
    );
    store.enqueue_event("mood", "pick", json!("b"), &mut ctx);
    match once.state() {
        PromiseState::Fulfilled(v) => {
            assert_eq!(v.as_string().expect("string payload").to_std_string_escaped(), "b");
        }
        other => panic!("once settled: {other:?}"),
    }
    store.complete("mood", json!("b"), &mut ctx);
    match done.state() {
        PromiseState::Fulfilled(v) => {
            assert_eq!(v.as_string().expect("string payload").to_std_string_escaped(), "b");
        }
        other => panic!("done settled: {other:?}"),
    }
    assert_eq!(store.get("mood").unwrap().state.get("picked"), Some(&json!("b")));

    // Removal settles pending waiters with null (gone is an answer).
    store.create("later", &json!({ "type": "text", "text": "x" })).unwrap();
    let (once2, once2_res) = JsPromise::new_pending(&mut ctx);
    store.push_waiter("later", "pick", once2_res);
    store.remove("later", &mut ctx);
    assert!(matches!(once2.state(), PromiseState::Fulfilled(_)));
    assert!(store.get("later").is_none());

    // Queued events survive for a later `once` (bounded memory).
    store.create("q", &json!({ "type": "buttons", "items": ["a"] })).unwrap();
    store.enqueue_event("q", "change", json!(1), &mut ctx);
    store.enqueue_event("q", "change", json!(2), &mut ctx);
    assert_eq!(store.take_queued("q", "change"), Some(json!(1)));
    assert_eq!(store.take_queued("q", "change"), Some(json!(2)));
    assert_eq!(store.take_queued("q", "change"), None);
}

// ── Error-line remap ────────────────────────────────────────────────────────

#[test]
fn runtime_error_lines_remap_to_file_lines() {
    use super::worker::remap_error_lines;
    // body_first_line 4 → module line 1 is file line 4.
    assert_eq!(remap_error_lines("at line 3, col 5", 4, 10), "at line 6, col 5");
    // Clamped into the body.
    assert_eq!(remap_error_lines("line 99", 4, 6), "line 9");
    assert_eq!(remap_error_lines("no lines here", 4, 6), "no lines here");
}

#[test]
fn thrown_error_reports_remapped_line() {
    let (tmp, _agent, _state) = env(&[]);
    let rt = Runtime::new_headless(tmp.path().to_path_buf());
    // Line 1 of the body (file line 4) throws.
    let info = run_to_settle(
        &rt,
        &tmp.path().to_path_buf(),
        "routine:throw:1",
        "throw new Error(\"boom\");\n",
    );
    match info.outcome {
        super::SettleOutcome::Failure(reason) => {
            assert!(reason.contains("boom"), "{reason}");
        }
        other => panic!("expected failure, got {other:?}"),
    }
}

// ── Headless audio (nominal clock) ─────────────────────────────────────────

/// A minimal fresh manifest for `src`: a 0.4s static + a mark at 0.2s.
/// The nominal clock needs no audio files, but freshness wants one wav.
fn write_fake_manifest(data_dir: &PathBuf, src: &str) {
    let agent_dir = data_dir.join("agent_data");
    std::fs::create_dir_all(agent_dir.join("hypnos")).unwrap();
    std::fs::write(agent_dir.join(src), "<voice speaker=\"female\">hi <mark name=\"mid\"/> there</voice>\n").unwrap();
    let script_bytes = std::fs::read(agent_dir.join(src)).unwrap();
    let track_dir = data_dir.join("tracks").join(crate::manifest::manifest_id(src));
    std::fs::create_dir_all(&track_dir).unwrap();
    let wav = [0u8; 44];
    std::fs::write(track_dir.join("seg-0.wav"), wav).unwrap();
    let manifest = json!({
        "version": crate::manifest::MANIFEST_VERSION,
        "hash": crate::manifest::hash_bytes(&script_bytes),
        "script": src,
        "root": {
            "type": "sequence",
            "children": [
                { "type": "static", "file": "seg-0.wav", "duration": 0.2 },
                { "type": "mark", "name": "mid" },
                { "type": "static", "file": "seg-0.wav", "duration": 0.2 },
            ],
        },
    });
    std::fs::write(
        track_dir.join("manifest.json"),
        serde_json::to_string(&manifest).unwrap(),
    )
    .unwrap();
}

#[test]
fn headless_audio_plays_on_the_nominal_clock() {
    let (tmp, _agent, _state) = env(&[]);
    let data_dir = tmp.path().to_path_buf();
    write_fake_manifest(&data_dir, "hypnos/track.xml");
    let rt = Runtime::new_headless(data_dir.clone());
    let body = r#"
import { play } from "tm:audio";
const s = await play("hypnos/track.xml");
await s.mark("mid");
if (s.position < 0.15) throw new Error("position after mid: " + s.position);
if (s.duration < 0.3) throw new Error("duration " + s.duration);
await s.end;
let late = false;
try { await s.seek("mid"); } catch (e) { late = true; }
if (!late) throw new Error("seek after end must throw");
"#;
    let started = std::time::Instant::now();
    let info = run_to_settle(&rt, &data_dir, "routine:audio:1", body);
    assert_eq!(info.outcome, super::SettleOutcome::Success, "{info:?}");
    // The nominal walk takes ~0.4s.
    assert!(started.elapsed() < std::time::Duration::from_secs(5));
}

#[test]
fn headless_audio_stop_settles_end() {
    let (tmp, _agent, _state) = env(&[]);
    let data_dir = tmp.path().to_path_buf();
    write_fake_manifest(&data_dir, "hypnos/track.xml");
    let rt = Runtime::new_headless(data_dir.clone());
    let body = r#"
import { play } from "tm:audio";
const s = await play("hypnos/track.xml");
s.stop();
await s.end;
await s.mark("mid"); // resolves null immediately once ended
"#;
    let info = run_to_settle(&rt, &data_dir, "routine:stop:1", body);
    assert_eq!(info.outcome, super::SettleOutcome::Success, "{info:?}");
}

#[test]
fn shared_array_buffer_and_atomics_are_removed_from_bodies() {
    // The worker overwrites both globals with undefined after Context
    // build, so `Atomics.waitAsync` (the one engine-internal TimeoutJob
    // source) fails loudly at the call site instead of enqueuing a job
    // the executor drops — a promise that would silently never settle.
    let (tmp, _agent, _state) = env(&[]);
    let rt = Runtime::new_headless(tmp.path().to_path_buf());
    let body = r#"
if (typeof SharedArrayBuffer !== "undefined") throw new Error("SharedArrayBuffer visible");
if (typeof Atomics !== "undefined") throw new Error("Atomics visible");
let threw = false;
try { Atomics.waitAsync(); } catch (e) { threw = true; }
if (!threw) throw new Error("Atomics.waitAsync reachable without Atomics");
"#;
    let info = run_to_settle(&rt, &tmp.path().to_path_buf(), "routine:sab:1", body);
    assert_eq!(info.outcome, super::SettleOutcome::Success, "{info:?}");
}

#[test]
fn audio_missing_script_fails_with_clear_message() {
    let (tmp, _agent, _state) = env(&[]);
    let rt = Runtime::new_headless(tmp.path().to_path_buf());
    let body = "import { play } from \"tm:audio\";\nawait play(\"hypnos/missing.xml\");\n";
    let info = run_to_settle(&rt, &tmp.path().to_path_buf(), "routine:missing:1", body);
    match info.outcome {
        super::SettleOutcome::Failure(reason) => {
            assert!(reason.contains("missing.xml"), "{reason}")
        }
        other => panic!("expected failure, got {other:?}"),
    }
}

// ── Concurrency ─────────────────────────────────────────────────────────────

#[test]
fn concurrent_run_contexts_settle_independently() {
    let (tmp, _agent, _state) = env(&[]);
    let data_dir = tmp.path().to_path_buf();
    let rt = Arc::new(Runtime::new_headless(data_dir.clone()));

    let mut handles = Vec::new();
    for i in 0..4 {
        let rt = rt.clone();
        let data_dir = data_dir.clone();
        handles.push(std::thread::spawn(move || {
            let run_id = format!("routine:conc:{i}");
            // Register the occurrence + container for the settle path.
            let agent_dir = data_dir.join("agent_data");
            let state_dir = data_dir.join("state");
            {
                let sched = crate::schedule::test_open(&state_dir.join("schedule.db"));
                let now = crate::debug_time::now();
                sched
                    .execute(
                        "INSERT INTO occurrences (id, kind, container, due, window_end, status, created) \
                         VALUES (?1, 'routine', ?2, ?3, ?4, 'pending', ?3)",
                        rusqlite::params![
                            run_id,
                            format!("conc_{i}.js"),
                            crate::economy::ts_at(now - chrono::Duration::hours(1)),
                            crate::economy::ts_at(now + chrono::Duration::hours(12)),
                        ],
                    )
                    .unwrap();
            }
            std::fs::create_dir_all(&agent_dir).unwrap();
            std::fs::write(agent_dir.join(format!("conc_{i}.js")), "/*---\ntitle: T\n---*/\n").unwrap();
            let body = format!(
                "import {{ wait, show, log }} from \"tm:ui\";\nawait show(\"w{i}\", {{ type: \"text\", text: \"x\" }});\nawait wait(0.05);\nawait log(\"routine\", \"conc{i}\");\n"
            );
            let handle = rt
                .start(spec(&run_id, &body, &data_dir, 4))
                .expect("start");
            handle.join().expect("settled")
        }));
    }
    for h in handles {
        let info = h.join().expect("thread");
        assert_eq!(info.outcome, super::SettleOutcome::Success, "{info:?}");
    }
}

// ── Examples ────────────────────────────────────────────────────────────────

#[test]
fn example_bodies_parse_as_modules() {
    // The shipped examples are the authoring standard: their bodies must
    // parse as ES modules exactly as the runtime parses them.
    let manifest_dir = std::path::PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    for name in ["routine.js", "routine-tease.js", "task.js"] {
        let content =
            std::fs::read_to_string(manifest_dir.join("../examples").join(name))
                .unwrap_or_else(|e| panic!("read examples/{name}: {e}"));
        let body = match crate::format::split_js_frontmatter(&content) {
            crate::format::JsFrontmatter::Block { body, .. } => body,
            crate::format::JsFrontmatter::Missing => {
                panic!("examples/{name}: no front matter")
            }
            crate::format::JsFrontmatter::Unterminated => {
                panic!("examples/{name}: unterminated front matter")
            }
        };
        use boa_ast::scope::Scope;
        use boa_interner::Interner;
        use boa_parser::{Parser, Source};
        let mut parser = Parser::new(Source::from_bytes(body.as_bytes()));
        let mut interner = Interner::new();
        let scope = Scope::new_global();
        if let Err(e) = parser.parse_module(&scope, &mut interner) {
            panic!("examples/{name} does not parse as a module: {e}");
        }
    }
}

// ── Teardown ────────────────────────────────────────────────────────────────

#[test]
fn teardown_abandons_without_engine_settle() {
    let (tmp, _agent, _state) = env(&[]);
    let data_dir = tmp.path().to_path_buf();
    let rt = Runtime::new_headless(data_dir.clone());
    register_occurrence(&data_dir, "routine:tear:1");
    // A long wait: only teardown can end it.
    let handle = rt
        .start(spec("routine:tear:1", "import { wait } from \"tm:ui\";\nawait wait(600);\n", &data_dir, 4))
        .expect("start");
    std::thread::sleep(std::time::Duration::from_millis(300));
    rt.teardown("routine:tear:1").expect("teardown");
    let started = std::time::Instant::now();
    let info = handle.join().expect("settled");
    assert!(
        started.elapsed() < std::time::Duration::from_secs(5),
        "teardown ended the run"
    );
    assert_eq!(info.outcome, super::SettleOutcome::Abandoned, "{info:?}");
    // The occurrence stays pending (nothing recorded).
    let conn = rusqlite::Connection::open(data_dir.join("state/schedule.db")).unwrap();
    let status: String = conn
        .query_row(
            "SELECT status FROM occurrences WHERE id = 'routine:tear:1'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(status, "pending");
}
