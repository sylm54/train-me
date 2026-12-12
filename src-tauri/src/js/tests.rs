//! Runtime-core unit tests — headless runs over a temp data dir. These
//! drive the real machinery: worker thread, executor, loader, op
//! dispatcher, widget store, audio nominal clock, and the engine settle
//! callback (temp schedule/economy DBs, like the schedule tests' `env`).

use std::path::PathBuf;
use std::sync::Arc;

use serde_json::json;

use super::ops::{RunKind, RunMode};
use super::{Runtime, StartSpec};

fn env(
    files: &[(&str, &str)],
) -> (
    tempfile::TempDir,
    PathBuf,
    PathBuf,
    std::sync::MutexGuard<'static, ()>,
) {
    // Every js test reads the engine clock (waits, activity stamps, the
    // nominal audio clock), and one test SHIFTS it
    // (`debug_time_skip_fast_forwards_a_pending_wait`). The offset is
    // process-global: hold the test clock lock for the whole test so a
    // concurrent shift can never land inside another test's wait window —
    // a wait whose deadline was computed at +300s stalls ~300 real
    // seconds once the offset resets, which is exactly the full-suite
    // failure this closes. Same serialization the schedule tests' env()
    // has held since `361da27`.
    let clock = crate::debug_time::lock_test_clock();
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
    (tmp, agent, state, clock)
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
        setup: None,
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

/// TypeScript variants: the container carries a `.ts` extension (the
/// worker strips types through tsr before boa sees the body) and the spec
/// names the .ts entry path.
fn container_ts_of(run_id: &str) -> String {
    format!("{}.ts", run_id.replace(':', "_"))
}

fn spec_ts(run_id: &str, body: &str, body_first_line: usize) -> StartSpec {
    StartSpec {
        kind: RunKind::Routine,
        run_id: run_id.to_string(),
        title: "Test routine".into(),
        body: body.to_string(),
        entry_path: format!("/{}", container_ts_of(run_id)),
        vars: [("streak".to_string(), json!(3))].into_iter().collect(),
        mode: RunMode::Headless,
        body_first_line,
        setup: None,
    }
}

/// Register the pending occurrence + `.ts` container so the engine settle
/// callback finds the run.
fn register_occurrence_ts(data_dir: &PathBuf, run_id: &str) {
    let agent_dir = data_dir.join("agent_data");
    let state_dir = data_dir.join("state");
    std::fs::create_dir_all(&agent_dir).unwrap();
    std::fs::write(agent_dir.join(container_ts_of(run_id)), "/*---
title: T
---*/
").unwrap();
    let sched = crate::schedule::test_open(&state_dir.join("schedule.db"));
    let now = crate::debug_time::now();
    sched
        .execute(
            "INSERT INTO occurrences (id, kind, container, due, window_end, status, created)              VALUES (?1, 'routine', ?2, ?3, ?4, 'pending', ?3)",
            rusqlite::params![
                run_id,
                container_ts_of(run_id),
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
    let (tmp, _agent, _state, _clock) = env(&[]);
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
    let (tmp, _agent, _state, _clock) = env(&[]);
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
    let (tmp, _agent, _state, _clock) = env(&[]);
    let rt = Runtime::new_headless(tmp.path().to_path_buf());
    let body = "import { x } from \"tm:nope\";\n";
    let info = run_to_settle(&rt, &tmp.path().to_path_buf(), "routine:badmod:1", body);
    match info.outcome {
        super::SettleOutcome::Failure(reason) => {
            assert!(reason.contains("tm:nope"), "reason names the module: {reason}");
            // The error names the whole known set.
            assert!(
                reason.contains("tm:fs") && reason.contains("tm:agent"),
                "reason lists the known modules: {reason}"
            );
        }
        other => panic!("expected failure, got {other:?}"),
    }
}

// ── tm:setup / tm:data — who may import what, and what crosses ──────────────

#[test]
fn tm_setup_is_onboarding_only() {
    // In any other run kind the import itself is a load error naming the
    // onboarding script as the one place `tm:setup` resolves.
    let (tmp, _agent, _state, _clock) = env(&[]);
    let rt = Runtime::new_headless(tmp.path().to_path_buf());
    let body = "import { load } from \"tm:setup\";\n";
    let info = run_to_settle(&rt, &tmp.path().to_path_buf(), "routine:nosetup:1", body);
    match info.outcome {
        super::SettleOutcome::Failure(reason) => {
            assert!(reason.contains("tm:setup is only available"), "{reason}");
        }
        other => panic!("expected a load error, got {other:?}"),
    }
}

#[test]
fn data_items_and_item_types() {
    let (tmp, _agent, state, _clock) = env(&[(
        "item_types.json",
        r#"{ "types": [
            { "id": "toy", "name": "Toy", "tags": ["quiet"],
              "metadata": [{ "id": "size", "type": "number", "unit": "cm" }] },
            { "id": "plug", "parent": "toy", "tags": ["insertable"] } ] }"#,
    )]);
    // One stored item, written the way the UI commands write it
    // (schema first, then a row).
    let db = state.join("inventory.db");
    crate::inventory::ensure_schema(&db).expect("inventory schema");
    rusqlite::Connection::open(&db)
        .unwrap()
        .execute(
            "INSERT INTO items (name, description, type, tags, meta, created_at, updated_at) \
             VALUES ('Rope', 'Ten meters', 'other', '[\"rope\"]', '{\"length\": 10}', 't', 't')",
            [],
        )
        .unwrap();
    let rt = Runtime::new_headless(tmp.path().to_path_buf());
    let body = r#"
import { items, itemTypes } from "tm:data";
const items_ = await items();
if (items_.length !== 1) throw new Error("items: " + JSON.stringify(items_));
const it = items_[0];
if (it.id !== 1 || it.name !== "Rope" || it.description !== "Ten meters" || it.type !== "other"
    || it.tags.join() !== "rope" || it.meta.length !== 10
    || it.created_at !== "t" || it.updated_at !== "t") {
  throw new Error("item: " + JSON.stringify(it));
}
const types = await itemTypes();
// Declared order, the implicit `other` last.
if (types.map((t) => t.id).join() !== "toy,plug,other") throw new Error("types: " + JSON.stringify(types));
// A child lists its own tags first, then its parent's, and inherits the
// parent's fields.
const plug = types[1];
if (plug.name !== "plug" || plug.parent !== "toy") throw new Error("plug: " + JSON.stringify(plug));
if (plug.tags.join() !== "insertable,quiet") throw new Error("plug tags: " + JSON.stringify(plug.tags));
const size = plug.metadata[0];
if (plug.metadata.length !== 1 || size.id !== "size" || size.label !== "size"
    || size.type !== "number" || size.unit !== "cm" || size.required !== false) {
  throw new Error("plug fields: " + JSON.stringify(plug.metadata));
}
if (types[0].name !== "Toy") throw new Error("the declared name is kept: " + JSON.stringify(types[0]));
if (types[2].tags.length !== 0 || types[2].metadata.length !== 0) {
  throw new Error("`other` declares nothing: " + JSON.stringify(types[2]));
}
"#;
    let info = run_to_settle(&rt, &tmp.path().to_path_buf(), "routine:items:1", body);
    assert_eq!(info.outcome, super::SettleOutcome::Success, "{info:?}");
}

#[test]
fn data_items_on_a_fresh_profile_is_empty() {
    // No inventory DB was ever created for this profile: the read
    // bootstraps the schema instead of failing.
    let (tmp, _agent, _state, _clock) = env(&[]);
    let rt = Runtime::new_headless(tmp.path().to_path_buf());
    let body = r#"
import { items } from "tm:data";
if ((await items()).length !== 0) throw new Error("a fresh profile has no items");
"#;
    let info = run_to_settle(&rt, &tmp.path().to_path_buf(), "routine:items:0", body);
    assert_eq!(info.outcome, super::SettleOutcome::Success, "{info:?}");
}

#[test]
fn fs_list_entries_have_the_documented_shape() {
    let (tmp, _agent, _state, _clock) = env(&[("notes/a.txt", "hi")]);
    let rt = Runtime::new_headless(tmp.path().to_path_buf());
    let body = r#"
import { list } from "tm:fs";
// The run's own container file sits at the root too — find the folder.
const dir = (await list()).find((e) => e.path === "notes");
if (!dir || dir.kind !== "dir" || dir.bytes !== 0 || dir.modified === null) {
  throw new Error("dir entry: " + JSON.stringify(dir));
}
const [file] = await list("notes");
if (file.path !== "notes/a.txt" || file.kind !== "file" || file.bytes !== 2 || file.modified === null) {
  throw new Error("file entry: " + JSON.stringify(file));
}
let refused = false;
try { await list("nope"); } catch (e) { refused = String(e?.message ?? e).includes("no such directory"); }
if (!refused) throw new Error("listing a missing directory must reject");
"#;
    let info = run_to_settle(&rt, &tmp.path().to_path_buf(), "routine:fslist:1", body);
    assert_eq!(info.outcome, super::SettleOutcome::Success, "{info:?}");
}

// ── TypeScript bodies (.ts): check + emit-strip, boa runs the emit ─────────

/// THE integration bar for `.ts` bodies: type annotations and interfaces
/// survive validation, the emit deletes them, and boa evaluates the
/// emitted output end to end (worker → parse → load → evaluate → settle).
#[test]
fn typescript_body_is_stripped_and_runs_under_boa() {
    let (tmp, _agent, _state, _clock) = env(&[]);
    let rt = Runtime::new_headless(tmp.path().to_path_buf());
    let data_dir = tmp.path().to_path_buf();
    register_occurrence_ts(&data_dir, "routine:tsrun:1");
    let body = r#"import { wait } from "tm:ui";
import { vars } from "tm:data";

interface Step {
  seconds: number;
}

type Phase = "breathing" | "done";

const steps: Step[] = [{ seconds: 0.01 }, { seconds: 0.01 }];
let phase: Phase = "breathing";
for (const step of steps) {
  await wait(step.seconds);
}
phase = "done";
if (vars.streak !== 3) {
  throw new Error(`streak was ${vars.streak}`);
}
await wait(phase === "done" ? 0 : 1);
"#;
    let handle = rt
        .start(spec_ts("routine:tsrun:1", body, 1))
        .expect("start");
    let info = handle.join().expect("settled");
    assert_eq!(info.outcome, super::SettleOutcome::Success, "{info:?}");
}

/// A type error refuses the emit: the run fails at start with the tsr
/// diagnostics — the validator's verdict, enforced at run time too.
#[test]
fn typescript_type_error_fails_the_run_with_ts_diagnostics() {
    let (tmp, _agent, _state, _clock) = env(&[]);
    let rt = Runtime::new_headless(tmp.path().to_path_buf());
    let data_dir = tmp.path().to_path_buf();
    register_occurrence_ts(&data_dir, "routine:tstype:1");
    let body = r#"import { wait } from "tm:ui";
const n: number = "x";
await wait(n);
"#;
    let handle = rt
        .start(spec_ts("routine:tstype:1", body, 1))
        .expect("start");
    let info = handle.join().expect("settled");
    match info.outcome {
        super::SettleOutcome::Failure(reason) => {
            assert!(reason.contains("TS2322"), "reason names the TS code: {reason}");
        }
        other => panic!("expected failure, got {other:?}"),
    }
}

/// Lowering features (an enum) are validator errors — and the run path
/// refuses them the same way (erasable syntax only: strip, never lower).
#[test]
fn typescript_enum_is_refused_by_erasable_syntax_only() {
    let (tmp, _agent, _state, _clock) = env(&[]);
    let rt = Runtime::new_headless(tmp.path().to_path_buf());
    let data_dir = tmp.path().to_path_buf();
    register_occurrence_ts(&data_dir, "routine:tsenum:1");
    let body = r#"import { wait } from "tm:ui";
enum M { A, B }
await wait(0.01);
"#;
    let handle = rt.start(spec_ts("routine:tsenum:1", body, 1)).expect("start");
    let info = handle.join().expect("settled");
    match info.outcome {
        super::SettleOutcome::Failure(reason) => {
            assert!(reason.contains("TS1294"), "reason names TS1294: {reason}");
        }
        other => panic!("expected failure, got {other:?}"),
    }
}

/// A `.ts` body's runtime error surfaces the author's line: the thrown
/// message carries the position through the emit's source map.
#[test]
fn typescript_syntax_error_fails_the_run() {
    let (tmp, _agent, _state, _clock) = env(&[]);
    let rt = Runtime::new_headless(tmp.path().to_path_buf());
    let data_dir = tmp.path().to_path_buf();
    register_occurrence_ts(&data_dir, "routine:tssyn:1");
    let body = r#"import { wait } from "tm:ui";
const x = ;
"#;
    let handle = rt.start(spec_ts("routine:tssyn:1", body, 1)).expect("start");
    let info = handle.join().expect("settled");
    match info.outcome {
        super::SettleOutcome::Failure(reason) => {
            assert!(
                reason.contains("TS") && (reason.contains("line 2") || reason.contains("1005") || reason.contains("1109")),
                "reason names the syntax error: {reason}"
            );
        }
        other => panic!("expected failure, got {other:?}"),
    }
}

/// A `.ts` sibling import: the loader resolves `./util` to `util.ts`,
/// strips it through the same pass, and the imported function runs.
#[test]
fn typescript_sibling_import_runs_end_to_end() {
    let (tmp, _agent, _state, _clock) = env(&[]);
    let rt = Runtime::new_headless(tmp.path().to_path_buf());
    let data_dir = tmp.path().to_path_buf();
    let agent_dir = data_dir.join("agent_data");
    register_occurrence_ts(&data_dir, "routine:tssib:1");
    std::fs::write(
        agent_dir.join("util.ts"),
        r#"export function twice(n: number): number {
  return n * 2;
}
"#,
    )
    .unwrap();
    let body = r#"import { wait } from "tm:ui";
import { twice } from "./util";
if (twice(2) !== 4) throw new Error("twice broke");
await wait(0.01);
"#;
    let handle = rt.start(spec_ts("routine:tssib:1", body, 1)).expect("start");
    let info = handle.join().expect("settled");
    assert_eq!(info.outcome, super::SettleOutcome::Success, "{info:?}");
}

/// The full `./util.ts` round trip: the emit rewrites the specifier to
/// `./util.js` (rewriteRelativeImportExtensions) and the loader falls
/// back to `util.ts` when no `util.js` exists.
#[test]
fn typescript_explicit_ts_sibling_import_round_trips() {
    let (tmp, _agent, _state, _clock) = env(&[]);
    let rt = Runtime::new_headless(tmp.path().to_path_buf());
    let data_dir = tmp.path().to_path_buf();
    let agent_dir = data_dir.join("agent_data");
    register_occurrence_ts(&data_dir, "routine:tsrtr:1");
    std::fs::write(
        agent_dir.join("util.ts"),
        r#"export function twice(n: number): number {
  return n * 2;
}
"#,
    )
    .unwrap();
    let body = r#"import { wait } from "tm:ui";
import { twice } from "./util.ts";
if (twice(21) !== 42) throw new Error("twice broke");
await wait(0.01);
"#;
    let handle = rt.start(spec_ts("routine:tsrtr:1", body, 1)).expect("start");
    let info = handle.join().expect("settled");
    assert_eq!(info.outcome, super::SettleOutcome::Success, "{info:?}");
}

// ── wait ────────────────────────────────────────────────────────────────────

#[test]
fn wait_ordering_and_timing() {
    let (tmp, _agent, _state, _clock) = env(&[]);
    let rt = Runtime::new_headless(tmp.path().to_path_buf());
    // The concurrency proof is the ORDERING: the short wait resolves
    // while the long one is still pending, so a dispatcher that ran ops
    // one-at-a-time would land "long" first (or stall the short one
    // behind the long). Absolute wall clock cannot distinguish
    // concurrent (0.15s) from serialized (0.17s) at these scales — its
    // only real content is "no gross stall", so it measures just the
    // concurrent section INSIDE the body and stays generous: the full
    // suite runs this test alongside ~500 others, and a 1.4s budget
    // around the whole run (worker startup + engine settle + their
    // sqlite work included) flaked under that parallel load.
    let body = r#"
import { wait } from "tm:ui";
const order = [];
const t0 = Date.now();
await Promise.all([
  (async () => { await wait(0.15); order.push("long"); })(),
  (async () => { await wait(0.02); order.push("short"); })(),
]);
if (order.join(",") !== "short,long") throw new Error("out of order: " + order);
const elapsed = Date.now() - t0;
if (elapsed > 5000) throw new Error("wait pipeline stalled: " + elapsed + "ms for two concurrent waits");
await wait(0.01);
"#;
    let info = run_to_settle(&rt, &tmp.path().to_path_buf(), "routine:wait:1", body);
    assert_eq!(info.outcome, super::SettleOutcome::Success, "{info:?}");
}

#[test]
fn debug_time_skip_fast_forwards_a_pending_wait() {
    // Debug-builds only: the time machine is compiled out in release.
    if !cfg!(debug_assertions) {
        return;
    }
    // env() holds the process-global test clock lock for the whole test —
    // this test SHIFTS the offset, so no concurrent engine-clock reader
    // may run inside that window (see `debug_time::TEST_CLOCK`).
    let (tmp, _agent, _state, _clock) = env(&[]);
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
    // The skip — not the wall clock — settled the wait: a real 120s wait
    // would blow any bound here, so the ceiling is a generous load guard
    // (the sliced loop re-checks within ~1s; the rest is suite-load
    // headroom for the engine settle path, same shape as
    // `wait_ordering_and_timing`).
    assert!(
        started.elapsed() < std::time::Duration::from_secs(10),
        "skip fast-forwarded the wait"
    );
}

// ── fail ────────────────────────────────────────────────────────────────────

#[test]
fn fail_first_wins_even_when_caught() {
    let (tmp, _agent, _state, _clock) = env(&[]);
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
    let (tmp, _agent, _state, _clock) = env(&[]);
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
    let (tmp, _agent, _state, _clock) = env(&[]);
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
    let (tmp, _agent, _state, _clock) = env(&[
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
    let (tmp, _agent, _state, _clock) = env(&[]);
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
    let (tmp, _agent, _state, _clock) = env(&[]);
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
    let (tmp, _agent, _state, _clock) = env(&[]);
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
    let (tmp, _agent, _state, _clock) = env(&[]);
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

/// Like `write_fake_manifest`, but with a zone the loopZone math can
/// target: [static .2, zone "warm" {mark, static .2}, static .2].
fn write_zone_manifest(data_dir: &PathBuf, src: &str) {
    let agent_dir = data_dir.join("agent_data");
    std::fs::create_dir_all(agent_dir.join("hypnos")).unwrap();
    std::fs::write(
        agent_dir.join(src),
        "<voice speaker=\"female\">a <zone name=\"warm\">warm <mark name=\"core\"/></zone> b</voice>\n",
    )
    .unwrap();
    let script_bytes = std::fs::read(agent_dir.join(src)).unwrap();
    let track_dir = data_dir.join("tracks").join(crate::manifest::manifest_id(src));
    std::fs::create_dir_all(&track_dir).unwrap();
    std::fs::write(track_dir.join("seg-0.wav"), [0u8; 44]).unwrap();
    let manifest = json!({
        "version": crate::manifest::MANIFEST_VERSION,
        "hash": crate::manifest::hash_bytes(&script_bytes),
        "script": src,
        "root": {
            "type": "sequence",
            "children": [
                { "type": "static", "file": "seg-0.wav", "duration": 0.2 },
                { "type": "zone", "name": "warm", "child": { "type": "sequence", "children": [
                    { "type": "mark", "name": "core" },
                    { "type": "static", "file": "seg-0.wav", "duration": 0.2 },
                ]}},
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
fn headless_loop_zone_n_passes_end_and_continue() {
    let (tmp, _agent, _state, _clock) = env(&[]);
    let data_dir = tmp.path().to_path_buf();
    write_zone_manifest(&data_dir, "hypnos/loop.xml");
    let rt = Runtime::new_headless(data_dir.clone());
    // Two passes of the 0.2s zone, then the rest plays out to the
    // pass-extended end (~0.8s) — `end` must settle, not park forever.
    let body = r#"
import { play } from "tm:audio";
const s = await play("hypnos/loop.xml");
await s.zone("warm");
s.loopZone("warm", 2);
await s.end;
"#;
    let started = std::time::Instant::now();
    let info = run_to_settle(&rt, &data_dir, "routine:loopn:1", body);
    assert_eq!(info.outcome, super::SettleOutcome::Success, "{info:?}");
    assert!(started.elapsed() < std::time::Duration::from_secs(5));
}

#[test]
fn headless_loop_zone_without_n_loops_until_stop() {
    let (tmp, _agent, _state, _clock) = env(&[]);
    let data_dir = tmp.path().to_path_buf();
    write_zone_manifest(&data_dir, "hypnos/loop.xml");
    let rt = Runtime::new_headless(data_dir.clone());
    // No `n`: the loop is unbounded — the re-armed zone mark resolves on
    // a later pass, and only `stop` ends the handle.
    let body = r#"
import { play } from "tm:audio";
const s = await play("hypnos/loop.xml");
await s.zone("warm");
s.loopZone("warm");
await s.mark("core");
s.stop();
await s.end;
"#;
    let info = run_to_settle(&rt, &data_dir, "routine:loopforever:1", body);
    assert_eq!(info.outcome, super::SettleOutcome::Success, "{info:?}");
}

#[test]
fn shared_array_buffer_and_atomics_are_removed_from_bodies() {
    // The worker overwrites both globals with undefined after Context
    // build, so `Atomics.waitAsync` (the one engine-internal TimeoutJob
    // source) fails loudly at the call site instead of enqueuing a job
    // the executor drops — a promise that would silently never settle.
    let (tmp, _agent, _state, _clock) = env(&[]);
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
    let (tmp, _agent, _state, _clock) = env(&[]);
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

// ── Programs (the `js` builtin's watch path) ────────────────────────────────

/// The data path the `js` bash builtin drives: start_program headless,
/// then watch `run_shared().settle` — a resolving body reports Success.
#[test]
fn program_settle_is_observable_for_the_js_builtin() {
    let (tmp, agent, state, _clock) = env(&[]);
    std::fs::create_dir_all(agent.join("js")).unwrap();
    std::fs::write(
        agent.join("js/quick.js"),
        "/*---\ntitle: Quick check\n---*/\nconst one = 1;\n",
    )
    .unwrap();
    crate::activity_db::ensure_schema(&agent.join("activity.db")).unwrap();
    let sched = crate::schedule::test_open(&state.join("schedule.db"));
    let econ = crate::schedule::test_open(&state.join("economy.db"));
    let rt = Runtime::new_headless(tmp.path().to_path_buf());
    let view = crate::schedule::start_program(
        &agent,
        &state,
        &sched,
        &econ,
        &rt,
        super::ops::RunMode::Headless,
        "js/quick.js",
    )
    .unwrap();
    let shared = rt.run_shared(&view.run_id).expect("run live");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let info = loop {
        if let Some(info) = shared.settle.lock().unwrap().take() {
            break info;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "program never settled"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    assert_eq!(info.outcome, super::SettleOutcome::Success, "{info:?}");
}

/// The builtin's timeout path: a parked body never settles on its own —
/// teardown (what the timeout does) publishes `Abandoned`.
#[test]
fn program_teardown_after_deadline_reports_abandoned() {
    let (tmp, agent, state, _clock) = env(&[]);
    std::fs::create_dir_all(agent.join("js")).unwrap();
    std::fs::write(
        agent.join("js/parked.js"),
        "/*---\ntitle: Parked\n---*/\nawait new Promise(() => {});\n",
    )
    .unwrap();
    crate::activity_db::ensure_schema(&agent.join("activity.db")).unwrap();
    let sched = crate::schedule::test_open(&state.join("schedule.db"));
    let econ = crate::schedule::test_open(&state.join("economy.db"));
    let rt = Runtime::new_headless(tmp.path().to_path_buf());
    let view = crate::schedule::start_program(
        &agent,
        &state,
        &sched,
        &econ,
        &rt,
        super::ops::RunMode::Headless,
        "js/parked.js",
    )
    .unwrap();
    let shared = rt.run_shared(&view.run_id).expect("run live");
    std::thread::sleep(std::time::Duration::from_millis(100));
    assert!(
        shared.settle.lock().unwrap().is_none(),
        "parked body must not settle on its own"
    );
    rt.teardown(&view.run_id).unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let info = loop {
        if let Some(info) = shared.settle.lock().unwrap().take() {
            break info;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "teardown never settled the run"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    assert_eq!(info.outcome, super::SettleOutcome::Abandoned, "{info:?}");
}

// ── Concurrency ─────────────────────────────────────────────────────────────

#[test]
fn concurrent_run_contexts_settle_independently() {
    let (tmp, _agent, _state, _clock) = env(&[]);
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
    for name in [
        "routine.js",
        "routine-tease.js",
        "task.js",
        "program.js",
        "screen.js",
        "onboarding.js",
    ] {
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
    let (tmp, _agent, _state, _clock) = env(&[]);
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

// ============================================================================
// tm:fs — sandbox-jailed files (§3.1/§3.3)
// ============================================================================

/// Run a body that must FAIL, returning the failure reason.
fn run_to_failure(rt: &Runtime, data_dir: &PathBuf, run_id: &str, body: &str) -> String {
    let info = run_to_settle(rt, data_dir, run_id, body);
    match info.outcome {
        super::SettleOutcome::Failure(reason) => reason,
        other => panic!("expected failure, got {other:?}"),
    }
}

#[test]
fn fs_text_round_trip() {
    let (tmp, _agent, _state, _clock) = env(&[]);
    let data_dir = tmp.path().to_path_buf();
    let rt = Runtime::new_headless(data_dir.clone());
    let body = r#"
import { writeText, readText, appendText, exists, remove } from "tm:fs";
if (await exists("notes/a.txt")) throw new Error("file existed before write");
await writeText("notes/a.txt", "one");
await appendText("notes/a.txt", "\ntwo");
const text = await readText("notes/a.txt");
if (text !== "one\ntwo") throw new Error("round trip: " + JSON.stringify(text));
if (!(await exists("notes/a.txt"))) throw new Error("exists after write");
await remove("notes/a.txt");
if (await exists("notes/a.txt")) throw new Error("exists after remove");
await remove("notes/a.txt"); // idempotent? No — missing remove rejects; this line must not run
throw new Error("remove of missing file did not reject");
"#;
    // The final `remove` rejects (missing file) — that IS the assertion;
    // every earlier statement held or the run would have failed differently.
    let reason = run_to_failure(&rt, &data_dir, "routine:fstext:1", body);
    assert!(
        reason.contains("no such file"),
        "remove of a missing file rejects: {reason}"
    );
}

#[test]
fn fs_bytes_round_trip_is_binary_identical() {
    let (tmp, _agent, _state, _clock) = env(&[]);
    let data_dir = tmp.path().to_path_buf();
    let rt = Runtime::new_headless(data_dir.clone());
    // Every byte value, NUL and 0xFF included — the side-channel must not
    // pass through JSON.
    let body = r#"
import { writeBytes, readBytes } from "tm:fs";
const bytes = new Uint8Array(256);
for (let i = 0; i < 256; i++) bytes[i] = i;
await writeBytes("bin/all.bin", bytes);
const back = await readBytes("bin/all.bin");
if (!(back instanceof Uint8Array)) throw new Error("readBytes must be a Uint8Array");
if (back.length !== 256) throw new Error("length " + back.length);
for (let i = 0; i < 256; i++) {
  if (back[i] !== i) throw new Error("byte " + i + " came back as " + back[i]);
}
"#;
    let info = run_to_settle(&rt, &data_dir, "routine:fsbytes:1", body);
    assert_eq!(info.outcome, super::SettleOutcome::Success, "{info:?}");
    // And the on-disk image really is those bytes.
    let written = std::fs::read(data_dir.join("agent_data/bin/all.bin")).unwrap();
    assert_eq!(written.len(), 256);
    assert_eq!(written[0], 0);
    assert_eq!(written[255], 255);
}

#[test]
fn fs_list_mkdir_move_copy() {
    let (tmp, _agent, _state, _clock) = env(&[]);
    let data_dir = tmp.path().to_path_buf();
    let rt = Runtime::new_headless(data_dir.clone());
    std::fs::create_dir_all(data_dir.join("agent_data/data")).unwrap();
    std::fs::write(data_dir.join("agent_data/data/seed.txt"), "s").unwrap();
    let body = r#"
import { list, mkdir, move, copy, remove } from "tm:fs";
const root = await list();
const seed = root.find((e) => e.path === "data");
if (!seed || seed.kind !== "dir") throw new Error("root listing missing data/: " + JSON.stringify(root));
await mkdir("data/nested");
await move("data/seed.txt", "data/nested/seed.txt");
await copy("data/nested/seed.txt", "data/copy.txt");
const nested = await list("data/nested");
if (nested.length !== 1 || nested[0].path !== "data/nested/seed.txt") {
  throw new Error("nested listing: " + JSON.stringify(nested));
}
if (typeof nested[0].bytes !== "number" || nested[0].bytes !== 1) {
  throw new Error("entry bytes: " + JSON.stringify(nested[0]));
}
if (!nested[0].modified) throw new Error("entry modified missing");
await copy("data/nested", "data/nested2");
const nested2 = await list("data/nested2");
if (nested2.length !== 1) throw new Error("recursive dir copy: " + JSON.stringify(nested2));
await remove("data/nested2");
"#;
    let info = run_to_settle(&rt, &data_dir, "routine:fslist:1", body);
    assert_eq!(info.outcome, super::SettleOutcome::Success, "{info:?}");
    assert!(data_dir.join("agent_data/data/nested/seed.txt").exists());
    assert!(data_dir.join("agent_data/data/copy.txt").exists());
    assert!(!data_dir.join("agent_data/data/nested2").exists());
}

#[test]
fn fs_escape_is_rejected() {
    let (tmp, _agent, _state, _clock) = env(&[]);
    let data_dir = tmp.path().to_path_buf();
    let rt = Runtime::new_headless(data_dir.clone());
    let reason = run_to_failure(
        &rt,
        &data_dir,
        "routine:fsesc:1",
        "import { readText } from \"tm:fs\";\nawait readText(\"../../outside.txt\");\n",
    );
    assert!(
        reason.contains("escape") || reason.contains("read"),
        "traversal escape is an op error: {reason}"
    );
}

#[test]
fn fs_carve_outs_refuse_app_managed_mutations() {
    let (tmp, _agent, _state, _clock) = env(&[]);
    let data_dir = tmp.path().to_path_buf();
    // A live activity DB (the app creates it on first log).
    crate::schedule::log_activity(&data_dir.join("agent_data"), "test", "seed", "x");
    std::fs::create_dir_all(data_dir.join("agent_data/docs/internal")).unwrap();
    std::fs::write(data_dir.join("agent_data/docs/internal/overview.md"), "app doc").unwrap();
    let rt = Runtime::new_headless(data_dir.clone());
    let body = r#"
import { writeText, appendText, remove, move, copy, readText } from "tm:fs";
const refusals = [];
const attempt = async (name, fn) => {
  try { await fn(); } catch (e) { refusals.push(name + ": " + e.message); return; }
  throw new Error(name + " was allowed");
};
await attempt("writeText activity.db", () => writeText("activity.db", "x"));
await attempt("appendText activity.db-journal", () => appendText("activity.db-journal", "x"));
await attempt("remove docs/internal", () => remove("docs/internal"));
await attempt("writeText docs/internal", () => writeText("docs/internal/evil.md", "x"));
await attempt("move docs/internal away", () => move("docs/internal/overview.md", "stolen.md"));
await attempt("copy onto activity.db", () => copy("docs/internal/overview.md", "activity.db"));
// Reads stay open (§3.3).
const doc = await readText("docs/internal/overview.md");
if (doc !== "app doc") throw new Error("docs read broke: " + doc);
const n = refusals.length;
if (n < 6) throw new Error("expected 6 refusals, got " + n);
"#;
    let info = run_to_settle(&rt, &data_dir, "routine:fscarve:1", body);
    assert_eq!(info.outcome, super::SettleOutcome::Success, "{info:?}");
    // Nothing was actually touched.
    assert_eq!(
        std::fs::read(data_dir.join("agent_data/docs/internal/overview.md")).unwrap(),
        b"app doc"
    );
}

// ============================================================================
// tm:db — rusqlite, one engine per file, DELETE pinned (§3.3)
// ============================================================================

#[test]
fn db_open_exec_query_close_round_trip() {
    let (tmp, _agent, _state, _clock) = env(&[]);
    let data_dir = tmp.path().to_path_buf();
    let rt = Runtime::new_headless(data_dir.clone());
    let body = r#"
import { open } from "tm:db";
const db = await open("store/things.db");
try {
  const created = await db.exec("CREATE TABLE things (name TEXT, n INTEGER)");
  if (created.changes !== 0) throw new Error("create changes: " + created.changes);
  const ins = await db.exec("INSERT INTO things VALUES (?1, ?2)", ["pin", 3]);
  if (ins.changes !== 1) throw new Error("insert changes: " + ins.changes);
  await db.exec("INSERT INTO things VALUES (?1, ?2)", ["frame", 10.5]);
  const rows = await db.query("SELECT name, n FROM things ORDER BY n DESC", []);
  if (rows.length !== 2) throw new Error("rows: " + JSON.stringify(rows));
  if (rows[0].name !== "frame" || rows[0].n !== 10.5) throw new Error("row0: " + JSON.stringify(rows[0]));
  const filtered = await db.query("SELECT n FROM things WHERE name = ?1", ["pin"]);
  if (filtered.length !== 1 || filtered[0].n !== 3) throw new Error("param query: " + JSON.stringify(filtered));
  const missing = await db.query("SELECT name FROM things WHERE name = ?1", ["nope"]);
  if (missing.length !== 0) throw new Error("empty query: " + JSON.stringify(missing));
  let errored = false;
  try { await db.query("SELECT nope FROM things"); } catch (e) { errored = true; }
  if (!errored) throw new Error("bad SQL must reject");
} finally {
  await db.close();
}
let closed = false;
try { await db.query("SELECT 1"); } catch (e) { closed = true; }
if (!closed) throw new Error("query after close must reject");
"#;
    let info = run_to_settle(&rt, &data_dir, "routine:dbtrip:1", body);
    assert_eq!(info.outcome, super::SettleOutcome::Success, "{info:?}");

    // The file exists and is in DELETE journal mode (the whole point of
    // the pin — a Turso snapshot round-trip must not lose commits).
    let conn = rusqlite::Connection::open(data_dir.join("agent_data/store/things.db")).unwrap();
    let mode: String = conn.query_row("PRAGMA journal_mode", [], |r| r.get(0)).unwrap();
    assert_eq!(mode.to_ascii_lowercase(), "delete");
}

#[test]
fn db_activity_db_is_readonly_only_and_docs_refuse_everything() {
    let (tmp, _agent, _state, _clock) = env(&[]);
    let data_dir = tmp.path().to_path_buf();
    // A live activity DB (the app creates it on first log; log_activity
    // swallows its own IO errors, so the dir must exist first).
    std::fs::create_dir_all(data_dir.join("agent_data")).unwrap();
    crate::schedule::log_activity(&data_dir.join("agent_data"), "test", "seed", "x");
    std::fs::create_dir_all(data_dir.join("agent_data/docs/internal")).unwrap();
    let rt = Runtime::new_headless(data_dir.clone());
    let body = r#"
import { open } from "tm:db";
const ro = await open("activity.db", { readonly: true });
const rows = await ro.query("SELECT feature, action FROM activity LIMIT 5", []);
if (rows.length < 1) throw new Error("readonly activity query: " + JSON.stringify(rows));
await ro.close();

const refusals = [];
const attempt = async (name, fn) => {
  try { await fn(); } catch (e) { refusals.push(name); return; }
  throw new Error(name + " was allowed");
};
await attempt("activity.db writable open", () => open("activity.db"));
await attempt("docs/internal open", () => open("docs/internal/x.db"));
await attempt("docs/internal readonly open", () => open("docs/internal/x.db", { readonly: true }));
if (refusals.length !== 3) throw new Error("expected 3 refusals, got " + refusals.length);
"#;
    let info = run_to_settle(&rt, &data_dir, "routine:dbcarve:1", body);
    assert_eq!(info.outcome, super::SettleOutcome::Success, "{info:?}");
}

#[test]
fn db_pool_dies_with_the_run() {
    use super::ops as ops_mod;
    let (tmp, _agent, _state, _clock) = env(&[]);
    let data_dir = tmp.path().to_path_buf();
    let rt = Runtime::new_headless(data_dir.clone());
    let body = r#"
import { open } from "tm:db";
import { wait as uiWait } from "tm:ui";
const db = await open("solo/pool.db"); // never closed — the run must reap it
await uiWait(0.05);
"#;
    let run_id = "routine:dbpool:1";
    let info = run_to_settle(&rt, &data_dir, run_id, body);
    assert_eq!(info.outcome, super::SettleOutcome::Success, "{info:?}");
    // The worker's exit closure dropped the run's whole map.
    assert!(
        !ops_mod::db_pool_has_run(run_id),
        "tm:db connections must not outlive the run"
    );
}

// ============================================================================
// tm:data — points / occurrences / chastity / today (+ run-id stamping)
// ============================================================================

#[test]
fn data_points_series_groups_by_local_day() {
    let (tmp, _agent, _state, _clock) = env(&[]);
    let data_dir = tmp.path().to_path_buf();
    // Ledger rows across two local days (inserted directly so the day
    // split is testable regardless of the wall clock).
    let econ = rusqlite::Connection::open(data_dir.join("state/economy.db")).unwrap();
    let now = crate::debug_time::now();
    let today_ts = crate::economy::ts_at(now);
    let yesterday_ts = crate::economy::ts_at(now - chrono::Duration::days(1));
    econ.execute(
        "INSERT INTO ledger (ts, delta, reason, source) VALUES (?1, 10, 'a', 's1')",
        rusqlite::params![yesterday_ts],
    )
    .unwrap();
    econ.execute(
        "INSERT INTO ledger (ts, delta, reason, source) VALUES (?1, 5, 'b', 's2')",
        rusqlite::params![yesterday_ts],
    )
    .unwrap();
    econ.execute(
        "INSERT INTO ledger (ts, delta, reason, source) VALUES (?1, -3, 'c', 's3')",
        rusqlite::params![today_ts],
    )
    .unwrap();

    let rt = Runtime::new_headless(data_dir.clone());
    let body = r#"
import { points } from "tm:data";
const { balance, series } = await points();
if (balance !== 12) throw new Error("balance: " + balance);
if (series.length !== 2) throw new Error("series: " + JSON.stringify(series));
const [y, t] = series;
if (y.delta !== 15 || y.balance !== 15) throw new Error("yesterday: " + JSON.stringify(y));
if (t.delta !== -3 || t.balance !== 12) throw new Error("today: " + JSON.stringify(t));
if (!/^\d{4}-\d{2}-\d{2}$/.test(y.day)) throw new Error("day shape: " + y.day);
"#;
    let info = run_to_settle(&rt, &data_dir, "routine:pts:1", body);
    assert_eq!(info.outcome, super::SettleOutcome::Success, "{info:?}");
}

#[test]
fn data_occurrences_returns_newest_first_history() {
    let (tmp, _agent, _state, _clock) = env(&[]);
    let data_dir = tmp.path().to_path_buf();
    let sched = crate::schedule::test_open(&data_dir.join("state/schedule.db"));
    let now = crate::debug_time::now();
    let insert = |id: &str, status: &str, resolved_days_ago: i64| {
        sched
            .execute(
                "INSERT INTO occurrences (id, kind, container, due, window_end, status, created, started, resolved) \
                 VALUES (?1, 'routine', 'routines/hist.js', ?2, ?3, ?4, ?2, ?2, ?5)",
                rusqlite::params![
                    id,
                    crate::economy::ts_at(now - chrono::Duration::days(resolved_days_ago + 1)),
                    crate::economy::ts_at(now - chrono::Duration::days(resolved_days_ago + 1) + chrono::Duration::hours(1)),
                    status,
                    crate::economy::ts_at(now - chrono::Duration::days(resolved_days_ago)),
                ],
            )
            .unwrap();
    };
    insert("o1", "completed", 2);
    insert("o2", "failed", 1);
    insert("o3", "completed", 0);

    let rt = Runtime::new_headless(data_dir.clone());
    let body = r#"
import { occurrences } from "tm:data";
const all = await occurrences("routines/hist.js");
if (all.length !== 3) throw new Error("all: " + JSON.stringify(all));
if (all[0].status !== "completed") throw new Error("newest first: " + JSON.stringify(all));
if (all[2].status !== "completed") throw new Error("oldest: " + JSON.stringify(all));
const two = await occurrences("routines/hist.js", { limit: 2 });
if (two.length !== 2 || two[0].status !== "completed") throw new Error("limit: " + JSON.stringify(two));
const none = await occurrences("routines/never.js");
if (none.length !== 0) throw new Error("empty: " + JSON.stringify(none));
"#;
    let info = run_to_settle(&rt, &data_dir, "routine:hist:1", body);
    assert_eq!(info.outcome, super::SettleOutcome::Success, "{info:?}");
}

#[test]
fn data_chastity_and_run_id_stamping() {
    let (tmp, _agent, _state, _clock) = env(&[]);
    let data_dir = tmp.path().to_path_buf();
    // A locked state with a timestamp — the hidden code must NOT cross.
    crate::chastity::ChastityState {
        locked: true,
        hidden_string: Some("top-secret".into()),
        revealed: false,
        locked_at: Some("2026-01-02T03:04:05+00:00".into()),
    }
    .save(&data_dir.join("state/chastity.json"))
    .unwrap();

    let rt = Runtime::new_headless(data_dir.clone());
    let body = r#"
import { chastity, runId } from "tm:data";
import { writeText, readText } from "tm:fs";
const st = await chastity();
if (st.locked !== true) throw new Error("locked: " + JSON.stringify(st));
if (st.lockedAt !== "2026-01-02T03:04:05+00:00") throw new Error("lockedAt: " + JSON.stringify(st));
const raw = JSON.stringify(st);
if (raw.includes("top-secret")) throw new Error("the hidden code crossed to a body");

// Run-id stamping (§3.1): the body namespaces its own output by runId.
// (Real routine run ids contain ':' — invalid in Windows file names — so
// a body that stamps file paths sanitizes first; this uses a plain id.)
await writeText(`out/${runId}.json`, raw);
const echoed = await readText(`out/${runId}.json`);
if (echoed !== raw) throw new Error("stamped file round trip");
"#;
    let info = run_to_settle(&rt, &data_dir, "stamp-run-1", body);
    assert_eq!(info.outcome, super::SettleOutcome::Success, "{info:?}");
    // The file landed namespaced under the sandbox.
    let stamped = data_dir.join("agent_data/out/stamp-run-1.json");
    assert!(stamped.exists(), "run-id-stamped output must exist");
}

#[test]
fn data_today_is_the_curated_summary() {
    let (tmp, _agent, _state, _clock) = env(&[]);
    let data_dir = tmp.path().to_path_buf();
    // A routine with a pending occurrence today, one open task, and one
    // goal template (its day-card shows up in the goals array).
    std::fs::create_dir_all(data_dir.join("agent_data/routines")).unwrap();
    std::fs::write(
        data_dir.join("agent_data/routines/daily.js"),
        "/*---\ntitle: Daily stretch\n---*/\n",
    )
    .unwrap();
    std::fs::create_dir_all(data_dir.join("agent_data/tasks")).unwrap();
    std::fs::write(
        data_dir.join("agent_data/tasks/stretch-goal.js"),
        "/*---\ntitle: Stretch goal\ngoal:\n  every: day\n  type: min\n  count: 3\n---*/\n",
    )
    .unwrap();
    let sched = crate::schedule::test_open(&data_dir.join("state/schedule.db"));
    let now = crate::debug_time::now();
    sched
        .execute(
            "INSERT INTO occurrences (id, kind, container, due, window_end, status, created) \
             VALUES ('o-today', 'routine', 'routines/daily.js', ?1, ?2, 'pending', ?1)",
            rusqlite::params![
                crate::economy::ts_at(now),
                crate::economy::ts_at(now + chrono::Duration::hours(2)),
            ],
        )
        .unwrap();
    sched
        .execute(
            "INSERT INTO task_instances (iid, template, title, assigned) \
             VALUES ('task:stretch:1', 'stretch', 'Stretch', ?1)",
            rusqlite::params![crate::economy::ts_at(now)],
        )
        .unwrap();

    let rt = Runtime::new_headless(data_dir.clone());
    let body = r#"
import { today } from "tm:data";
const t = await today();
if (!/^\d{4}-\d{2}-\d{2}$/.test(t.day)) throw new Error("day: " + JSON.stringify(t.day));
if (typeof t.balance !== "number") throw new Error("balance: " + JSON.stringify(t));
// The harness registered this run's own occurrence too — find ours.
const item = t.timeline.find((i) => i.container === "routines/daily.js");
if (!item) throw new Error("timeline: " + JSON.stringify(t.timeline));
if (item.title !== "Daily stretch" || item.status !== "pending") {
  throw new Error("timeline item: " + JSON.stringify(item));
}
if (t.tasks.length !== 1 || t.tasks[0].title !== "Stretch") {
  throw new Error("tasks: " + JSON.stringify(t.tasks));
}
if (!Array.isArray(t.goals)) throw new Error("goals must be an array");
const goal = t.goals.find((g) => g.path === "tasks/stretch-goal.js");
if (!goal) throw new Error("goal card missing: " + JSON.stringify(t.goals));
if (goal.title !== "Stretch goal" || goal.target !== 3 || goal.unit !== "count") {
  throw new Error("goal card: " + JSON.stringify(goal));
}
if (goal.today_count !== 0 || goal.status !== "open" || goal.has_body !== false) {
  throw new Error("goal day state: " + JSON.stringify(goal));
}
"#;
    let info = run_to_settle(&rt, &data_dir, "routine:today:1", body);
    assert_eq!(info.outcome, super::SettleOutcome::Success, "{info:?}");
}

#[test]
fn data_goal_progress_reads_the_goal_day_ledger() {
    let (tmp, _agent, _state, _clock) = env(&[]);
    let data_dir = tmp.path().to_path_buf();
    std::fs::create_dir_all(data_dir.join("agent_data/tasks")).unwrap();
    std::fs::write(
        data_dir.join("agent_data/tasks/practice.js"),
        "/*---\ntitle: Practice\ngoal:\n  every: day\n  type: min\n  minutes: 40\n---*/\n",
    )
    .unwrap();
    // `today()` builds the summary, which ensures today's goal row — the
    // read must see it.
    let rt = Runtime::new_headless(data_dir.clone());
    let body = r#"
import { today, goalProgress } from "tm:data";
await today();
const rows = await goalProgress("practice");
if (!Array.isArray(rows) || rows.length !== 1) {
  throw new Error("rows: " + JSON.stringify(rows));
}
const r = rows[0];
if (r.target !== 40 || r.unit !== "minutes" || r.status !== "open") {
  throw new Error("row: " + JSON.stringify(r));
}
if (typeof r.day !== "string" || typeof r.count !== "number") {
  throw new Error("row shape: " + JSON.stringify(r));
}
try {
  await goalProgress("not-a-template-here");
  throw new Error("missing template must reject");
} catch (e) {
  if (!String(e).includes("not-a-template-here")) throw new Error("wrong error: " + e);
}
"#;
    let info = run_to_settle(&rt, &data_dir, "routine:goal-read:1", body);
    assert_eq!(info.outcome, super::SettleOutcome::Success, "{info:?}");
}

// ============================================================================
// tm:agent — wake + decide (§9.3)
// ============================================================================

#[test]
fn agent_wake_rejects_without_a_bound_runtime() {
    // Unit tests never register the AGENT_WAKE hook, so the promise must
    // reject with the clear message (the app binds it in agent::init).
    let (tmp, _agent, _state, _clock) = env(&[]);
    let data_dir = tmp.path().to_path_buf();
    let rt = Runtime::new_headless(data_dir.clone());
    let body = r#"
import { wake } from "tm:agent";
let msg = "";
try { await wake("hello"); } catch (e) { msg = String(e && e.message || e); }
if (!msg.includes("not initialised")) throw new Error("wake without a runtime must reject clearly: " + msg);
"#;
    let info = run_to_settle(&rt, &data_dir, "routine:wake:1", body);
    assert_eq!(info.outcome, super::SettleOutcome::Success, "{info:?}");
}

#[test]
fn agent_decide_falls_back_locally_without_a_model() {
    // No settings.json in the temp dir → no API key → every request kind
    // answers from the deterministic fallback, marked source "local".
    let (tmp, _agent, _state, _clock) = env(&[]);
    let data_dir = tmp.path().to_path_buf();
    let rt = Runtime::new_headless(data_dir.clone());
    let body = r#"
import { decide } from "tm:agent";
const cls = await decide({ kind: "classify", labels: ["sleep", "tidy"], context: "it is late" });
if (cls.label !== "sleep") throw new Error("classify fallback: " + JSON.stringify(cls));
if (cls.source !== "local" || cls.confidence !== 0) throw new Error("classify marks: " + JSON.stringify(cls));

const yn = await decide({ kind: "yesno", question: "Is it late?", context: "23:50" });
if (yn.yes !== false || yn.source !== "local") throw new Error("yesno fallback: " + JSON.stringify(yn));

const p = await decide({ kind: "probability", statement: "It rains.", context: "cloudy" });
if (p.p !== 0.5 || p.source !== "local") throw new Error("probability fallback: " + JSON.stringify(p));

let bad = "";
try { await decide({ kind: "nonsense" }); } catch (e) { bad = String(e && e.message || e); }
if (!bad.includes("unknown kind")) throw new Error("malformed request must reject: " + bad);
"#;
    let info = run_to_settle(&rt, &data_dir, "routine:decide:1", body);
    assert_eq!(info.outcome, super::SettleOutcome::Success, "{info:?}");
}

// ============================================================================
// Programs — js/*.js, RunKind::Program, log-only settle (§6)
// ============================================================================

#[test]
fn program_settles_log_only_with_no_occurrence() {
    let (tmp, _agent, _state, _clock) = env(&[]);
    let data_dir = tmp.path().to_path_buf();
    let agent_dir = data_dir.join("agent_data");
    let state_dir = data_dir.join("state");
    // The program file (front matter + body), reachable at js/night-check.js.
    std::fs::create_dir_all(agent_dir.join("js")).unwrap();
    std::fs::write(
        agent_dir.join("js/night-check.js"),
        "/*---\ntitle: Night check\n---*/\n",
    )
    .unwrap();
    let rt = Runtime::new_headless(data_dir.clone());
    let start = |rt: &Runtime, body: &str, src: &str| {
        std::fs::write(agent_dir.join(src), format!("/*---\ntitle: Night check\n---*/\n{body}")).unwrap();
        let sched = crate::schedule::test_open(&state_dir.join("schedule.db"));
        let econ = crate::schedule::test_open(&state_dir.join("economy.db"));
        crate::schedule::start_program(
            &agent_dir,
            &state_dir,
            &sched,
            &econ,
            rt,
            RunMode::Headless,
            src,
        )
        .expect("start_program")
    };

    // Success: settles log-only (no engine record — no occurrence, no
    // actions), with `program`/`start` and `program`/`done` in activity.
    let view = start(&rt, "import { log } from \"tm:ui\";\nawait log(\"program\", \"custom\");\n", "js/night-check.js");
    assert_eq!(view.kind, "program");
    assert_eq!(view.title, "Night check");
    let handle = rt
        .start(crate::js::StartSpec {
            kind: RunKind::Program,
            run_id: view.run_id.clone(),
            title: view.title.clone(),
            body: "import { log } from \"tm:ui\";\nawait log(\"program\", \"custom\");\n".into(),
            entry_path: format!("/{}", "js/night-check.js"),
            vars: Default::default(),
            mode: RunMode::Headless,
            body_first_line: 4,
            setup: None,
        })
        .expect("start");
    let info = handle.join().expect("settled");
    assert_eq!(info.outcome, super::SettleOutcome::Success, "{info:?}");
    assert!(info.lines.is_empty() && info.balance.is_none(), "no engine record: {info:?}");

    let actions: Vec<(String, String)> = {
        let conn = rusqlite::Connection::open(agent_dir.join("activity.db")).unwrap();
        let mut stmt = conn
            .prepare("SELECT action, details FROM activity WHERE feature = 'program' ORDER BY id")
            .unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .filter_map(Result::ok)
            .collect()
    };
    assert!(
        actions.iter().any(|(a, _)| a == "start"),
        "program/start logged: {actions:?}"
    );
    assert!(
        actions.iter().any(|(a, d)| a == "done" && d.contains("Night check")),
        "program/done logged with the title: {actions:?}"
    );

    // Failure: logs `program`/`fail` with the reason; no occurrence rows
    // were ever created (programs have no scheduling).
    let view2 = start(&rt, "throw new Error(\"the check said no\");\n", "js/night-check.js");
    let handle = rt
        .start(crate::js::StartSpec {
            kind: RunKind::Program,
            run_id: view2.run_id.clone(),
            title: view2.title.clone(),
            body: "throw new Error(\"the check said no\");\n".into(),
            entry_path: "/js/night-check.js".into(),
            vars: Default::default(),
            mode: RunMode::Headless,
            body_first_line: 4,
            setup: None,
        })
        .expect("start");
    let info = handle.join().expect("settled");
    assert!(matches!(info.outcome, super::SettleOutcome::Failure(_)), "{info:?}");
    let conn = rusqlite::Connection::open(agent_dir.join("activity.db")).unwrap();
    let fails: Vec<String> = {
        let mut stmt = conn
            .prepare("SELECT details FROM activity WHERE feature = 'program' AND action = 'fail'")
            .unwrap();
        stmt.query_map([], |r| r.get(0)).unwrap().filter_map(Result::ok).collect()
    };
    assert!(
        fails.iter().any(|d| d.contains("the check said no")),
        "fail reason logged: {fails:?}"
    );
    let sched = crate::schedule::test_open(&state_dir.join("schedule.db"));
    let occurrences: i64 = sched
        .query_row("SELECT COUNT(*) FROM occurrences", [], |r| r.get(0))
        .unwrap();
    assert_eq!(occurrences, 0, "programs never touch the occurrence ledger");
}

#[test]
fn start_program_rejects_bad_paths_and_grammar() {
    let (tmp, _agent, _state, _clock) = env(&[]);
    let data_dir = tmp.path().to_path_buf();
    let agent_dir = data_dir.join("agent_data");
    let state_dir = data_dir.join("state");
    std::fs::create_dir_all(agent_dir.join("js")).unwrap();
    // A program wearing the routine grammar (schedule key) is invalid.
    std::fs::write(
        agent_dir.join("js/bad.js"),
        "/*---\ntitle: Bad\nschedule: daily\n---*/\n",
    )
    .unwrap();
    let sched = crate::schedule::test_open(&state_dir.join("schedule.db"));
    let econ = crate::schedule::test_open(&state_dir.join("economy.db"));
    let rt = Runtime::new_headless(data_dir.clone());

    let err = crate::schedule::start_program(
        &agent_dir, &state_dir, &sched, &econ, &rt, RunMode::Headless, "js/bad.js",
    )
    .expect_err("scheduled program must refuse to start");
    assert!(err.contains("no scheduling"), "{err}");

    let err = crate::schedule::start_program(
        &agent_dir, &state_dir, &sched, &econ, &rt, RunMode::Headless, "routines/daily.js",
    )
    .expect_err("non-js/ path must refuse");
    assert!(err.contains("js/"), "{err}");
}

#[test]
fn run_id_stamps_are_per_run_and_reachable_in_vars_and_module() {
    let (tmp, _agent, _state, _clock) = env(&[]);
    let data_dir = tmp.path().to_path_buf();
    let rt = Runtime::new_headless(data_dir.clone());
    // runId (the tm:data export) is the FILENAME-SAFE spelling of the run
    // id the runtime started: internal ids carry `:`/`/` (occurrence and
    // instance keys), which are illegal in Windows file names and would
    // break the documented `out/<runId>.json` pattern.
    let body = r#"
import { runId } from "tm:data";
if (runId !== "routine_stamp_1") throw new Error("runId mismatch: " + runId);
"#;
    let info = run_to_settle(&rt, &data_dir, "routine:stamp:1", body);
    assert_eq!(info.outcome, super::SettleOutcome::Success, "{info:?}");
}

// ============================================================================
// Screens — screens/*.js, RunKind::Screen, stay-mounted (§7)
// ============================================================================

use super::ops::{Snapshot, WorkerMsg};

/// A headless screen spec (the runtime core is mode-agnostic — the
/// engine layer's `start_screen` refuses headless opens; tests drive the
/// core directly, like every other run kind's tests).
fn screen_spec(run_id: &str, body: &str, _data_dir: &PathBuf) -> StartSpec {
    StartSpec {
        kind: RunKind::Screen,
        run_id: run_id.to_string(),
        title: "Dashboard".into(),
        body: body.to_string(),
        entry_path: "/screens/dashboard.js".into(),
        vars: Default::default(),
        mode: RunMode::Headless,
        body_first_line: 4,
        setup: None,
    }
}

/// Attach by snapshot (what `tm_attach_run` does for a late-attaching
/// renderer): ask the worker for its current widget records. Polls until
/// `want` records exist (the ops behind a screen's first render run
/// through the async dispatcher) or ~4s pass.
fn snapshot_records(handle: &super::RunHandle, want: usize) -> Vec<serde_json::Value> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(4);
    loop {
        let (tx, rx) = tokio::sync::oneshot::channel::<Snapshot>();
        handle
            .send(WorkerMsg::GetSnapshot { reply: tx })
            .expect("screen worker alive");
        let snap = rx.blocking_recv().expect("snapshot reply");
        if snap.records.len() >= want || std::time::Instant::now() > deadline {
            return snap.records;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// Engine-side silence: screens record nothing — no occurrence rows
/// beyond the fixture baseline, no activity lines (the `engine_settle`
/// Screen arm), whatever the outcome.
fn assert_screen_recorded_nothing(data_dir: &PathBuf, expected_occurrences: i64) {
    let sched = crate::schedule::test_open(&data_dir.join("state/schedule.db"));
    let occurrences: i64 = sched
        .query_row("SELECT COUNT(*) FROM occurrences", [], |r| r.get(0))
        .unwrap();
    assert_eq!(
        occurrences, expected_occurrences,
        "screens never touch the occurrence ledger"
    );
    // One seed row exists (feature "test"); the screen itself adds none.
    let conn = rusqlite::Connection::open(data_dir.join("agent_data/activity.db")).unwrap();
    let screens: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM activity WHERE feature = 'screen'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(screens, 0, "screens record no activity lines");
}

#[test]
fn screen_stays_mounted_queries_tm_data_and_renders_blocks() {
    // THE acceptance case: a screen that queries tm:data (points,
    // occurrences, chastity) and renders blocks — fresh render on open,
    // stays mounted (never resolves), torn down on navigation, nothing
    // recorded engine-side.
    let (tmp, _agent, _state, _clock) = env(&[]);
    let data_dir = tmp.path().to_path_buf();

    // Engine data to query: a 12-point balance and two resolved
    // occurrences for `routines/tease.js`.
    let econ = rusqlite::Connection::open(data_dir.join("state/economy.db")).unwrap();
    let now = crate::debug_time::now();
    econ.execute(
        "INSERT INTO ledger (ts, delta, reason, source) VALUES (?1, 15, 'a', 's1')",
        rusqlite::params![crate::economy::ts_at(now - chrono::Duration::days(1))],
    )
    .unwrap();
    econ.execute(
        "INSERT INTO ledger (ts, delta, reason, source) VALUES (?1, -3, 'b', 's2')",
        rusqlite::params![crate::economy::ts_at(now)],
    )
    .unwrap();
    let sched = crate::schedule::test_open(&data_dir.join("state/schedule.db"));
    for (i, status) in ["completed", "failed"].iter().enumerate() {
        let at = crate::economy::ts_at(now - chrono::Duration::days(1 + i as i64));
        sched
            .execute(
                "INSERT INTO occurrences (id, kind, container, due, window_end, status, created, resolved) \
                 VALUES (?1, 'routine', 'routines/tease.js', ?2, ?3, ?4, ?2, ?5)",
                rusqlite::params![
                    format!("occ{i}"),
                    at,
                    crate::economy::ts_at(now - chrono::Duration::days(i as i64)),
                    status,
                    crate::economy::ts_at(now - chrono::Duration::hours(12)),
                ],
            )
            .unwrap();
    }
    // Activity DB exists with one non-screen seed row (so the
    // record-nothing assertion reads a real table).
    std::fs::create_dir_all(data_dir.join("agent_data")).unwrap();
    crate::schedule::log_activity(&data_dir.join("agent_data"), "test", "seed", "x");

    let rt = Runtime::new_headless(data_dir.clone());
    let body = r#"
import { show, wait } from "tm:ui";
import { points, occurrences, chastity } from "tm:data";
const pts = await points(7);
if (pts.balance !== 12) throw new Error("balance: " + pts.balance);
await show("balance", {
  type: "stat",
  title: "Points",
  rows: [{ label: "balance", value: pts.balance }],
});
const hist = await occurrences("routines/tease.js", { limit: 5 });
if (hist.length !== 2) throw new Error("history: " + JSON.stringify(hist));
if (hist[0].status !== "completed") throw new Error("newest first: " + JSON.stringify(hist));
await show("history", { type: "text", text: hist.length + " days tracked, newest " + hist[0].status });
const lock = await chastity();
await show("lock", { type: "text", text: lock.locked ? "locked" : "unlocked" });
// Stay mounted: screens never resolve — this loop is the shape.
while (true) { await wait(3600); }
"#;
    let handle = rt
        .start(screen_spec("screen:screens/dashboard.js:1", body, &data_dir))
        .expect("start");

    // The three blocks rendered, in creation order, with validated props.
    let records = snapshot_records(&handle, 3);
    assert_eq!(records.len(), 3, "blocks: {records:?}");
    let ids: Vec<&str> = records.iter().filter_map(|r| r["id"].as_str()).collect();
    assert_eq!(ids, vec!["balance", "history", "lock"], "creation order: {records:?}");
    let types: Vec<&str> = records.iter().filter_map(|r| r["type"].as_str()).collect();
    assert_eq!(types, vec!["stat", "text", "text"], "types: {records:?}");
    assert_eq!(
        records[0]["props"]["rows"][0]["value"], serde_json::json!(12),
        "tm:data points reached the block: {records:?}"
    );

    // Navigation away: teardown drops the stay-mounted context.
    rt.teardown("screen:screens/dashboard.js:1").expect("teardown");
    let info = handle.join().expect("settled");
    assert_eq!(info.outcome, super::SettleOutcome::Abandoned, "{info:?}");
    assert!(info.lines.is_empty() && info.balance.is_none(), "no engine record: {info:?}");
    assert_screen_recorded_nothing(&data_dir, 2); // only the tm:data fixture rows
}

#[test]
fn screen_body_failure_records_nothing() {
    // A buggy screen body: the failure surfaces to the mounted view
    // (tm-run-settled reason) and nowhere else — no occurrence, no
    // activity line.
    let (tmp, _agent, _state, _clock) = env(&[]);
    let data_dir = tmp.path().to_path_buf();
    std::fs::create_dir_all(data_dir.join("agent_data")).unwrap();
    crate::schedule::log_activity(&data_dir.join("agent_data"), "test", "seed", "x");
    let rt = Runtime::new_headless(data_dir.clone());
    let body = r#"
import { show } from "tm:ui";
await show("x", { type: "text", text: "partial render" });
throw new Error("screen bug");
"#;
    let handle = rt
        .start(screen_spec("screen:screens/broken.js:1", body, &data_dir))
        .expect("start");
    let info = handle.join().expect("settled");
    match info.outcome {
        super::SettleOutcome::Failure(reason) => {
            assert!(reason.contains("screen bug"), "{reason}");
        }
        other => panic!("expected failure, got {other:?}"),
    }
    assert_screen_recorded_nothing(&data_dir, 0);
}

#[test]
fn screen_and_session_run_simultaneously() {
    // The N-concurrent-contexts smoke: a stay-mounted screen and a
    // routine session live on the SAME runtime; the session settles
    // while the screen stays mounted; teardown then ends the screen.
    let (tmp, _agent, _state, _clock) = env(&[]);
    let data_dir = tmp.path().to_path_buf();
    let rt = Runtime::new_headless(data_dir.clone());

    // The screen: renders a block, then never resolves.
    let screen_body = r#"
import { show, wait } from "tm:ui";
await show("live", { type: "text", text: "screen is up" });
while (true) { await wait(3600); }
"#;
    let screen = rt
        .start(screen_spec("screen:screens/live.js:1", screen_body, &data_dir))
        .expect("screen start");
    let records = snapshot_records(&screen, 1);
    assert_eq!(records.len(), 1, "{records:?}");

    // The session: settles success while the screen is mounted.
    let info = run_to_settle(
        &rt,
        &data_dir,
        "routine:session:1",
        "import { wait } from \"tm:ui\";\nawait wait(0.01);\n",
    );
    assert_eq!(info.outcome, super::SettleOutcome::Success, "{info:?}");

    // The screen outlived the session's settle and is still answering.
    let records = snapshot_records(&screen, 1);
    assert_eq!(records.len(), 1, "screen still mounted: {records:?}");

    // Then navigation tears it down.
    rt.teardown("screen:screens/live.js:1").expect("teardown");
    let info = screen.join().expect("settled");
    assert_eq!(info.outcome, super::SettleOutcome::Abandoned, "{info:?}");
}

#[test]
fn start_screen_rejects_bad_paths_grammar_and_headless() {
    let (tmp, _agent, _state, _clock) = env(&[]);
    let data_dir = tmp.path().to_path_buf();
    let agent_dir = data_dir.join("agent_data");
    let state_dir = data_dir.join("state");
    std::fs::create_dir_all(agent_dir.join("screens")).unwrap();
    // A screen wearing the routine grammar is invalid.
    std::fs::write(
        agent_dir.join("screens/bad.js"),
        "/*---\ntitle: Bad\nschedule: daily\n---*/\n",
    )
    .unwrap();
    // A valid screen (used for the headless refusal).
    std::fs::write(agent_dir.join("screens/ok.js"), "/*---\ntitle: Ok\n---*/\n").unwrap();
    let sched = crate::schedule::test_open(&state_dir.join("schedule.db"));
    let econ = crate::schedule::test_open(&state_dir.join("economy.db"));
    let rt = Runtime::new_headless(data_dir.clone());

    let err = crate::schedule::start_screen(
        &agent_dir, &state_dir, &sched, &econ, &rt, RunMode::Headless, "screens/bad.js",
    )
    .expect_err("scheduled screen must refuse to parse");
    assert!(err.contains("does not exist on screens"), "{err}");

    let err = crate::schedule::start_screen(
        &agent_dir, &state_dir, &sched, &econ, &rt, RunMode::Headless, "js/nope.js",
    )
    .expect_err("non-screens/ path must refuse");
    assert!(err.contains("screens live at"), "{err}");

    // The headless no-op degradation (§7: "always Attached — screens are
    // a UI concept"): opening a screen with no webview is refused;
    // nothing starts and nothing records.
    let err = crate::schedule::start_screen(
        &agent_dir, &state_dir, &sched, &econ, &rt, RunMode::Headless, "screens/ok.js",
    )
    .expect_err("headless open must refuse");
    assert!(err.contains("no headless screen"), "{err}");
    assert_eq!(rt.live_run_count(), 0, "refused open leaves no run context behind");
}

// ── Settle guarantee ────────────────────────────────────────────────────────

/// A worker that never reported its end (engine error, panic) is reported
/// by the thread owner — once, and never for a run that already settled
/// or whose id a replacement took over.
#[test]
fn unreported_settle_is_emitted_once_and_only_when_owed() {
    use std::sync::atomic::Ordering;
    let fresh = || {
        let (op_tx, _op_rx) = tokio::sync::mpsc::unbounded_channel();
        let (worker_tx, _worker_rx) = std::sync::mpsc::channel();
        super::ops::RunShared::new(
            "program:owed:1".into(),
            RunKind::Program,
            "owed".into(),
            PathBuf::new(),
            PathBuf::new(),
            RunMode::Headless,
            op_tx,
            worker_tx,
            1,
            None,
        )
    };
    let shared = fresh();
    assert!(super::worker::settle_unreported(&shared, "program:owed:1", "engine died"));
    // Reported now — a second report would settle the view twice.
    assert!(!super::worker::settle_unreported(&shared, "program:owed:1", "again"));
    assert!(shared.settled_emitted.load(Ordering::Relaxed));

    // A settle the worker already sent (or give-up's pre-mark).
    let shared = fresh();
    shared.settled_emitted.store(true, Ordering::Relaxed);
    assert!(!super::worker::settle_unreported(&shared, "program:owed:1", "late"));

    // A superseded run: the id belongs to its replacement.
    let shared = fresh();
    shared.superseded.store(true, Ordering::Relaxed);
    assert!(!super::worker::settle_unreported(&shared, "program:owed:1", "late"));
    assert!(!shared.settled_emitted.load(Ordering::Relaxed));
}
