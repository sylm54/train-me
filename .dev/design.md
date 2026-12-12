# train-me overhaul — implementation design

This document is the implementation contract for the agreed overhaul. Every
builder works from it phase by phase. Ground rules: breaking changes are
fine (nothing shipped must be preserved), delete dead code instead of
shimming it, and the Rust parser (`src-tauri/src/format.rs`) is the single
source of truth for the feature-file grammar — the framework CLI mirror
(`tools/framework-cli`) follows it, never the other way around.

Line references below were verified against the working tree during the
design pass and re-verified after **work areas A+B landed** (commits
`f1fe277` — boa runtime replaces the iframe bridge — and `361da27` —
test-clock serialization). Areas A and B are recorded below as *as-built*
(they are the foundation later phases build on); areas C–K are the
forward contract. A final cold review found one load-bearing break and
several gaps in the landed wiring; the code-side fixes (audio-end
reporting, the render-branch-only leak, the SAB/Atomics global removal)
landed with this pass and are recorded as errata in §4.4 and §0 — the
forward-looking items (audio-sink rule, settle-race guard) are scheduled
in phase 3. boa API facts were verified against the vendored 0.22.0
sources under
`~/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f/`
(`JobExecutor` at `boa_engine-0.22.0/src/job.rs:795`, `ModuleLoader` at
`src/module/loader/mod.rs:148` — re-checked this pass) and are exercised
by the landed runtime's test suite (`src-tauri/src/js/tests.rs`).

---

## 0. Verified facts this design stands on

Everything in this section was read from the tree or the vendored crates
during the design pass; later phases do not need to re-derive them.

**boa 0.22 (vendored at `~/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f/boa_engine-0.22.0`):**

- `JobExecutor` trait (`src/job.rs:795`): `enqueue_job(self: Rc<Self>, job: Job, context: &mut Context)`, `run_jobs(self: Rc<Self>, context: &mut Context) -> JsResult<()>`, overridable `run_jobs_async`. Implementors are `Rc`-held and set via `ContextBuilder::job_executor(Rc<Q>)` (`src/context/mod.rs:1151`).
- `Job` enum (`src/job.rs:709`): `PromiseJob`, `AsyncJob(NativeAsyncJob)`, `TimeoutJob`, `IntervalJob`, `GenericJob`, plus a finalization-registry job. `NativeJob::new(FnOnce(&mut Context) -> JsResult<JsValue>)` (`src/job.rs:73`) — the shape we resolve host-op completions with.
- `ModuleLoader` trait (`src/module/loader/mod.rs:148`): one async method `load_imported_module(self: Rc<Self>, referrer: Referrer, request: ModuleRequest, context: &RefCell<&mut Context>) -> JsResult<Module>`, plus optional `init_import_meta`. `Referrer` is `Module(Module) | Realm(Realm) | Script(Script)` and carries `path()` (`src/module/loader/mod.rs:113`). `ModuleRequest::specifier()` is a `JsString`.
- `Module::parse(src: Source, realm: Option<Realm>, context) -> JsResult<Self>` (`src/module/mod.rs:272`) parses **module-goal** source; top-level `await` is real — `SourceTextModule` carries `has_tla` (`src/module/source.rs:455`) and the full async-evaluation machinery (`:1348`, `:1111`).
- `Module::evaluate(&self, context) -> JsResult<JsPromise>` (`src/module/mod.rs:581`) — a module with TLA settles through the returned promise; `Module::load(context) -> JsPromise` loads the import graph first, `Module::link(context) -> JsResult<()>` links.
- `Module::synthetic(export_names: &[JsString], evaluation_steps: SyntheticModuleInitializer, path: Option<PathBuf>, realm: Option<Realm>, context) -> Self` (`src/module/mod.rs:306`); the initializer is `Fn(&SyntheticModule, &T, &mut Context) -> JsResult<()> + Copy` with `T: Trace` captures and calls `synthetic.set_export(name, value)` (`src/module/synthetic.rs:201`, `:95`).
- `JsPromise::new_pending(context) -> (Self, ResolvingFunctions)` (`src/object/builtins/jspromise.rs:219`), `resolve`/`reject`/`state`/`then` all present.
- `JsValue::from_json(&serde_json::Value, context)` and `JsValue::to_json(context)` (`src/value/conversions/serde_json.rs:40`, `:115`) — the JSON boundary for op args/results (JSON-typed only — bytes go the side-channel, below).
- `Source::from_bytes(bytes)` and `Source::from_reader(reader, path: Option<&Path>)` (`boa_parser-0.22.0/src/source/mod.rs:39`, `:115`) — the entry module gets its file path via `from_reader`.
- boa features (`boa_engine-0.22.0/Cargo.toml`): default = `float16, xsum, temporal`. We take `default-features = false` plus `annex-b` (legacy regex/html-comment syntax authors may use); Temporal is dropped to save compile time. Relax later if a body needs it.
- No engine-side `setTimeout` in `boa_engine` core (that lives in `boa_wintertc`/`boa_runtime`, which we do **not** add). Core *does* enqueue `TimeoutJob`s from `Atomics.waitAsync` with a timeout (`src/builtins/atomics/futex.rs:562`, enqueued at `:594`) — no *host fn* ever creates a timer job, but a body could: `SharedArrayBuffer` and `Atomics` are unconditionally registered builtins in a default boa context (`src/builtins/mod.rs:260`, global binding at `:398`), so `Atomics.waitAsync(sab, i, v, timeout)` is otherwise plain callable JS, and dropping the `TimeoutJob`/`IntervalJob` executor arms would leave such a promise silently never settling. **Closed this pass, at the source:** the worker overwrites both globals with `undefined` right after `Context` build (`js/worker.rs`, `register_global_property` — legal because global built-ins are spec-configurable), turning the only reachable construction into a loud `TypeError` at the call site; regression-tested in `js/tests.rs` (`shared_array_buffer_and_atomics_are_removed_from_bodies`). The executor's drop arms stay as defense-in-depth for any future engine-internal source. (The give-up/teardown asymmetry that governed this hazard remains true for any *other* stuck-worker cause, mainly synchronous loops: only give-up is worker-independent — `give_up_blocking` runs `fail_run_inner` from the manager side (`js/mod.rs:218`) — while plain teardown needs the worker to consume the message (`js/worker.rs:283-288`) and deregister from its own exit closure (`js/mod.rs:163-168`); a sync-looped worker does neither and its thread persists until process exit, the §2.2 limitation.)
- Byte arrays cross the engine boundary as real buffers: `JsArrayBuffer::from_byte_block(AlignedVec<u8>, ctx)` and `JsArrayBuffer::to_vec()` (`src/object/builtins/jsarraybuffer.rs:103`, `:285`), `JsUint8Array::from_array_buffer(buffer, ctx)` / `from_iter` (`src/object/builtins/jstypedarray.rs:1020`, `:1074`) — the `tm:fs` bytes API does not go through JSON (`JsValue::to_json` is JSON-typed only).
- `Job::FinalizationRegistryCleanupJob(NativeAsyncJob)` exists (`src/job.rs:757`; variant docs `:730-755`): the job **suspends awaiting an engine signal** — routing it into the async queue and `block_on`-ing it parks the run thread forever, and boa's docs recommend running it separately from other jobs and excluding it from `run_jobs` exit conditions (`SimpleJobExecutor` keeps a dedicated `finalization_registry_jobs` queue, `src/job.rs:873`). The host hook is spec-optional ("Implementations may omit FinalizationRegistry callbacks for any reason", `src/job.rs:746`).
- Module loading itself rides the custom executor: `SourceTextModule` enqueues its load continuation as an async job (`src/module/source.rs:611`), and dynamic `import()` calls the loader through the same machinery (`src/vm/opcode/call/mod.rs:352`) — draining `run_jobs` settles `Module::load` and `import()` expressions alike.
- `ContextBuilder::build()` is fallible (`JsResult<Context>`, `src/context/mod.rs:1195`). `JsValue::to_json` returns `JsResult<Option<Value>>` — `Ok(None)` is `undefined` (`src/value/conversions/serde_json.rs:115`); the op bridge maps it to JSON `null` (§2.3).
- **Strict mode:** modules are strict by spec — and bodies were already strict before the switch: the (deleted) iframe shim opened with `"use strict"` and `eval`'d the body inside it. The landed module runtime (`validators.rs:689` `check_js_syntax`, module-goal) therefore changed nothing about strictness; §2.4 makes strictness an explicit, documented contract (the docs pass, area K, is what writes it down).

**Existing code this design builds on:**

- Worker-thread pattern for `!Send` engines: `src-tauri/src/bash.rs:106` (`create_bash_sandbox`) — dedicated OS thread, `mpsc` requests, `oneshot` replies, tokio multi-thread runtime inside the thread for `block_on`. The js runtime follows it (`js/mod.rs:161`, `std::thread::Builder` per run).
- Sandbox path containment: `bash::resolve_under(root, rel)` (used across `schedule.rs`).
- Widget store semantics (event queue, `once` waiters, removal-settles-null, state snapshots): originally `src/widgets/store.ts`, now ported to Rust as `src-tauri/src/js/store.rs` (area A landed; the webview class is deleted).
- Widget prop validation: Rust-side since area A — `js/widgets.rs:132` (`validate_widget_props`), per-type validators in the same file; the webview `src/widgets/registry.tsx` keeps only the component map + `WidgetControl` contract.
- Run claim / window guard / actions: `schedule.rs:1132` (`v2_start_run`), `:1437` (`finish_run_inner` window guard), `:228` (`execute_actions`), `Action::Agent` → `AGENT_WAKE` hook at `schedule.rs:286` (dispatch at `:296`).
- Run-context vars: `schedule.rs:921` (`build_run_context`).
- Habit day accounting (count/minutes, min/max, immediate max-breach, day resolve): `schedule.rs:1642` (`habit_log_inner`), `:737` (`habit_day_resolve`); `habit_days` schema in `ensure_schema`, `schedule.rs:62`/`:87`.
- Headless precedent: `agent_wakes.rs:785` (`cold_wake` building `AgentRuntime::new_headless(data_dir)` with no Tauri app/webview).
- Agent provider layer for `tm.agent.decide`: `agent/providers.rs:80` (`ModelHandle`, non-streaming `completion()` at `:114`), `config_for` slot fallback at `:128`.
- Audio playback is webview-side by design (HTML media via the loopback server; the loopback server exists because Android chokes on `asset://` streaming, `src-tauri/Cargo.toml` axum comment). Since area A the webview audio manager is `src/lib/runtime/scriptHandle.ts` (rewritten, event-driven — §4.4).
- Docs seeding: `bash.rs:621` (`seed_internal_docs`, `include_str!` from `src-tauri/internal-docs/` → `agent_data/docs/internal/`, overwritten on change); examples seeding at `bash.rs:559`.

---

## 1. Architecture overview

The engine, the JS runtime, and all timing move into Rust. The webview
becomes a pure renderer + input surface driven by Tauri events and a small
set of invoke commands.

```
┌───────────────────────────── Rust process ─────────────────────────────┐
│  engine (schedule.rs, economy.rs, …)        agent runtime (runner.rs) │
│        │ claim/run/actions                          │ AGENT_WAKE hook │
│        ▼                                            ▼                 │
│  js::Runtime  ── one OS thread per run context (boa Context, !Send)   │
│   │  TmJobExecutor + TmModuleLoader + tm: synthetic modules           │
│   │  host fns → OpRequest ──► tokio (fs / rusqlite / timers /         │
│   │                          audio-webview hop / providers)           │
│   │  ◄── OpCompleted / WidgetEvent / AudioState / Teardown messages   │
│   ▼                                                                    │
│  events out (AppHandle when attached):  tm-run-started, tm-widget-op, │
│  tm-audio-op, tm-run-settled, …          ◄─ invoke: tm_widget_event,  │
│                                          tm_audio_event, tm_attach, … │
└────────────────────────────────────────────────────────────────────────┘
                                  │ Tauri IPC
                  ▌───────────────▼─────────────────┐
                  │ webview: Stage(s), ScreenView,  │
                  │ audio manager, Today, Chat      │
                  └─────────────────────────────────┘
```

Four run kinds share one runtime: **routine** sessions, **task** sessions,
**programs** (`js/*.js`, new), and **screens** (`screens/*.js`, new —
stay-mounted, never settle). Screens and a session can be mounted at once;
each run context is an independent thread, so N simultaneous contexts are
free. As built, `RunKind` (`js/ops.rs:46`) has the `Routine`/`Task` arms;
`Program` and `Screen` land in areas D and F.

Mode is orthogonal to kind: `RunMode::Attached(AppHandle)` (webview alive,
even if backgrounded) vs `RunMode::Headless` (no Tauri app at all — the
`agent_wakes` cold path) — `js/ops.rs:38`. UI ops degrade deterministically
headless (§8).

---

## 2. Work area A — the JS runtime in Rust (`src-tauri/src/js/`) — **LANDED** (`f1fe277`)

This area is implemented; the record below is what later phases build on.
`AppState` holds `pub js: Arc<js::Runtime>` (`src-tauri/src/lib.rs:96`);
`js::Runtime::new_headless(data_dir)` exists for the cold path/tests.

### 2.1 Files and responsibilities (as built)

| File | Responsibility |
| --- | --- |
| `src-tauri/src/js/mod.rs` | Public surface: `Runtime` (manager, run registry, idempotent `start` for re-opened runs), `StartSpec`, `RunHandle`, `teardown`/`give_up_blocking`, and all `tm_*` Tauri commands. |
| `src-tauri/src/js/worker.rs` | Per-run OS thread (`js-<run_id>`): builds the `Context`, `Module::parse` → `load` (settled by draining `run_jobs`) → `link` → `evaluate`, owns the message loop, pending-op promise map, first-wins `fail`, settle callback into the engine, and `remap_error_lines` (boa line → file line). |
| `src-tauri/src/js/executor.rs` | `TmJobExecutor` implementing `JobExecutor` (`src/job.rs:795`): internal `RefCell` queues for `PromiseJob`/`AsyncJob`/`GenericJob` (modeled on `SimpleJobExecutor`, `src/job.rs:873`). **No cross-thread waker** (`executor.rs:26-31`): the `Context` is only ever touched from the run's own worker thread, jobs are enqueued only while the worker is executing engine code or resolving a message, so the queues are quiescent by the time the worker parks on its message channel. `TimeoutJob`/`IntervalJob` dropped by explicit arm — no host fn creates them, and the body-reachable source is closed at the root: the worker overwrites `SharedArrayBuffer`/`Atomics` with `undefined` after `Context` build, so `Atomics.waitAsync` throws at the call site instead of enqueueing a job (§0; the arms remain as defense-in-depth); `Job::FinalizationRegistryCleanupJob` dropped **by explicit match arm, not an accidental `_ =>` catch-all** (the enum is `#[non_exhaustive]`) — the job suspends awaiting an engine signal, so queueing-and-`block_on`-ing it would park the run thread forever (`src/job.rs:757`, docs `:730-755`), and the host hook is spec-optional: `FinalizationRegistry` cleanup callbacks simply never fire. `run_jobs` drains `PromiseJob`/`AsyncJob`/`GenericJob` to completion; `NativeAsyncJob` futures are polled inline with `futures_lite::future::block_on` (engine-internal futures — module loads and dynamic imports settle this way, §0). |
| `src-tauri/src/js/loader.rs` | `TmModuleLoader`: resolves `tm:*` specifiers to per-run synthetic modules (§3.1) and every other specifier to files under the agent sandbox root; per-run module cache so one `(referrer, specifier)` pair yields the same `Module` across imports within a run. |
| `src-tauri/src/js/ops.rs` | The tokio side: `RuntimeEnv`, `RunMode`/`RunKind`/`RunShared`, `OpRequest`/`OpKind` dispatcher (one spawned task per op — concurrent), `WorkerMsg` enum, debug-time-aware sliced `wait`, manifest pipeline + headless nominal audio clock, `Snapshot` for late attach. `OpKind` today: `Wait`, `Log`, `Notify`, `WidgetSave`, `AudioPrepare`, `AudioPlay`, `AudioControl`. `tm:fs`/`tm:db`/full `tm:data` (§3.3) and `tm:agent` (§9.3) add ops here. |
| `src-tauri/src/js/store.rs` | Rust port of the old webview widget store: widget records, event queues, done/once waiters, removal-settles-null, state snapshots, `Snapshot` replies. |
| `src-tauri/src/js/widgets.rs` | All per-type widget prop validators + the framework `area`/`z` props (still present — §5.1 deletes them). No React here — validation only. |
| `src-tauri/src/js/modules/mod.rs` | `synthetic_module(core, EXPORTS, build)` — the shared builder for `tm:` modules (`Module::synthetic` + `SyntheticModuleInitializer::from_copy_closure_with_captures` over a `Trace`-safe `CoreCapture`). **This is the extension point for the phase 5/9 module files (`fs.rs`, `db.rs`, `agent.rs`).** |
| `src-tauri/src/js/modules/{ui,audio,data}.rs` | The landed `tm:` surfaces (§3): `ui` = wait/show/hide/notify/fail/log/attached + the widget-handle native object; `audio` = prepare/play + `AudioHandle`; `data` = vars/runId (full `tm:data` lands in phase 5). |
| `src-tauri/src/js/audio.rs` | Worker-side audio handle state cache + the prepared-script tree; nominal-position math ported from `src/lib/runtime/scriptTree.ts` for headless mark/zone/timeUntil. |
| `src-tauri/src/js/tests.rs` | Runtime-core tests — 20 `#[test]` fns here plus 5 widget-validator tests in `js/widgets.rs`: 25 in the whole `js::` module (`cargo test --manifest-path src-tauri/Cargo.toml js::`): TLA modules, wait ordering + debug-time skip, headless stubs, per-run imports, nominal-clock audio, concurrency, teardown, examples parse, SAB/Atomics removal. |

`src-tauri/build.rs` declares the Common-Controls v6 manifest dependency for
test binaries (js tests root the Tauri command machinery, whose comctl32
imports otherwise kill the test exe with `STATUS_ENTRYPOINT_NOT_FOUND`).

### 2.2 Run lifecycle (worker thread) — as built

`js::Runtime::start(spec)` spawns the thread and registers a `LiveRun`;
`start` on an already-live run id returns the existing handle (session view
re-open → `tm_attach_run`). Loop as designed: drain `try_recv` messages
(`OpCompleted` resolves pending promises, `WidgetEvent`/`WidgetState`/
`WidgetDone`/`AudioEvent`/`AudioStarted`/`AudioCtl`/`WidgetSaveResult`/
`GetSnapshot` update caches and settle waiters, `Teardown` breaks) →
`executor.run_jobs` → settle checks (fail flag; entry promise
fulfilled/rejected) → park on `rx.recv()`. Teardown mid-`await` drops the
context (pending promises are GC'd, the body never resumes). Known
limitation, accepted and documented for authors: a **synchronous** infinite
loop cannot be interrupted; with per-run threads the damage is one parked
thread and the engine-side give-up still fails the run.

**Known race in the landed code, to close in phase 3 (engine guard):**
give-up racing a concurrent natural settle can double-fire engine
actions. `settled_emitted` (`js/mod.rs:213`) dedupes only the *event*. If
the worker breaks `Success` just after a message drain that found no
`Teardown` while `give_up_blocking` has sent `Teardown` (`js/mod.rs:215`)
and is running `fail_run_inner` (`:218`), then `finish_run_inner`
(worker thread) and `fail_run_inner` (manager thread) both execute.
`finish_run_inner`'s writes are status-guarded
(`schedule.rs:1462-1466` task, `:1495` occurrence — `marked == 0`
early-return skips the actions), but `fail_run_inner`'s are not:
`schedule.rs:1551` (`UPDATE task_instances SET status = 'failed' WHERE
iid = ?1`) and `:1574` (occurrences, same shape) are unconditional,
each followed by failure actions — in the finish-commits-first order,
success *and* failure actions both fire and a completed run is flipped
to failed. The window is exactly a give-up click landing as the body
completes. Phase 3 gives `fail_run_inner` the same status-guarded
transitions (`UPDATE … WHERE … AND status IN (…)`; skip the actions
when 0 rows changed) so both paths are idempotent at the DB level and
first-committer wins; phase 4's `engine_settle` `RunKind` switch must
route every kind through the guarded paths, never beside them.

### 2.3 Host functions returning `JsPromise` — as built

Every async host fn creates a pending `JsPromise`, registers its
resolving functions under an op id, and sends an `OpRequest` over the
unbounded channel to the tokio dispatcher (§2.1 `ops.rs`). Timing is
Rust-owned and debug-time-machine aware: `Wait` computes its deadline from
`debug_time::now()` and re-checks on a sliced sleep loop (each slice
`min(remaining, 1s)`, then re-read the shifted clock), so a debug
time-machine skip fast-forwards pending waits the same way it moves
window/lapse logic. (The test that exercises this shifts the process-global
engine clock; `debug_time::TEST_CLOCK` serializes it against schedule
tests reading the clock — `361da27`.) In release builds the offset is
const-0 and the loop is just a sleep. `fail(reason)` is first-wins and
returns `Err(JsError)`; if the body catches it and resolves anyway, the
settle check still reports failure with the recorded reason.

### 2.4 Line offsets (validator ↔ runtime alignment) — as built

Bodies are parsed and evaluated verbatim as modules on both sides:

- `validators.rs::check_js_syntax` (`validators.rs:689`) parses
  module-goal (`parser.parse_module`) and maps
  `file_line = body_first_line + L - 1`, clamped to the body's last line
  (`validators.rs:711`; `js_body_first_line` at `format.rs:506`).
  `import`/`export` and top-level `await` are legal (they execute — the
  landed runtime evaluates modules with real TLA).
- Runtime rejections: the worker surfaces `JsError` messages through
  `remap_error_lines` (`js/worker.rs`), applied at parse/link/evaluate and
  on settle (`js/worker.rs:198`, `:230`, `:236`); errors are reported as
  file-absolute lines whenever boa provides them.
- **Bodies are strict-mode code — explicitly.** Modules are strict by
  spec; bodies were already strict before (see §0). The contract is
  written down for authors in area K (FORMAT.md + `tm.d.ts`): implicit
  globals throw `ReferenceError` at runtime, `with`/octal literals/
  duplicate parameters are parse errors. No validator warning for implicit
  globals: assignment to an undeclared name is *syntactically* fine in
  strict code — the failure is a runtime `ReferenceError` the validator's
  parse-only check cannot see.

### 2.5 Files deleted by this area — deleted

`src/lib/runtime/bridge.ts`, `src/lib/runtime/routineRuntime.ts`, the
hidden-iframe creation path, the ambient `tm` object, and the webview
`src/widgets/store.ts` are gone. `src/lib/runtime/` now holds
`runRenderer.ts` (per-run record store fed by events), the rewritten
`scriptHandle.ts` (event-driven audio manager, §4.4), and `scriptTree.ts`.

---

## 3. Work area B — the `tm:` module surface

Importable virtual modules instead of an ambient `tm`. The loader
recognizes exactly the bare specifiers `tm:ui`, `tm:audio`, `tm:fs`,
`tm:db`, `tm:data`, `tm:agent`; anything else resolves as a sandbox file
(§3.2). Each `tm:` module is built per run via
`modules/mod.rs::synthetic_module` whose initializer `set_export`s native
functions (`src/module/mod.rs:306`, `src/module/synthetic.rs:201`). As
built, `tm:ui`, `tm:audio`, and `tm:data` (vars/runId only) exist;
`tm:fs`, `tm:db`, the full `tm:data`, and `tm:agent` are phase 5/9 work
(§3.3, §9.3) — unknown `tm:` specifiers are load errors today
(`js/loader.rs:65-70`, the `other` arm). `tm.d.ts` (§10) is the
authoring contract.

**Op-bridge bytes side-channel — landed with areas A/B (phase 5 uses it,
does not build it).** The envelope already carries bytes end-to-end:
`OpValue::{Json, Bytes}` (`js/ops.rs:228`), `WorkerMsg::OpCompleted {
op_id, result: Result<OpValue, String> }` (`js/ops.rs:236`), and
`OpRequest._bytes: Option<Vec<u8>>` (`js/ops.rs:288` — currently unused
by the landed op set; `tm:fs`'s `writeBytes` is its first user).
Worker-side conversion is implemented: `OpValue::Bytes` → `Uint8Array`
over a fresh buffer (`bytes_to_uint8array`, `js/worker.rs:511` —
`JsArrayBuffer::from_byte_block` + `JsUint8Array::from_array_buffer`);
the outgoing direction reads a `Uint8Array` argument on the worker via
`JsArrayBuffer::to_vec` (§0) and ships it in `_bytes`. Arbitrary bytes
never ride the JSON envelope (`JsValue::to_json` is JSON-typed only, §0).
Arg extraction converts outgoing values with `JsValue::to_json`; its
`Ok(None)` (an `undefined` argument, `serde_json.rs:115`) is sent as JSON
`null` — the boundary is defined as undefined≡null, and host fns that
care distinguish absence via `args.len()` before conversion. Phase 5's
work is the `tm:fs` ops themselves plus a round-trip test
(`writeBytes` → `readBytes` binary-identical).

### 3.1 Module list with signatures

```ts
// tm:ui — stage, timing, user-visible stream
export function wait(seconds: number): Promise<null>;
export function show(id: string, props: WidgetProps): Promise<WidgetHandle>;
export function hide(target: string | WidgetHandle): Promise<null>;
export function notify(text: string): Promise<null>;
export function fail(reason: string): never;   // throws synchronously (rejects the module); `never` in tm.d.ts says so
export function log(feature: string, action: string, details?: unknown): Promise<null>;
export const attached: boolean;   // true when a webview renders this run
// (widget events: w.on/w.once — handles below; screens poll + wait, §7)

// tm:audio — prerendered TTS scripts
export function prepare(src: string): Promise<null>;
export function play(src: string): Promise<AudioHandle>;
export interface AudioHandle { /* §4.4 — pause/resume/stop/setVolume/
    setSpeed/position/duration/playing/end/mark/zone/timeUntil/seek/loopZone */ }

// tm:fs — general files under the agent sandbox root (agent_data/)
// Mutating ops are refused on app-managed paths (§3.3): activity.db and
// docs/internal/** are read-only to bodies.
export function readText(path: string): Promise<string>;
export function writeText(path: string, contents: string): Promise<null>;
export function appendText(path: string, contents: string): Promise<null>;
export function readBytes(path: string): Promise<Uint8Array>;   // bytes ride the op bridge's side-channel, not JSON (§2.1)
export function writeBytes(path: string, bytes: Uint8Array): Promise<null>;
export function list(path?: string): Promise<FileEntry[]>;   // { path, kind: "file"|"dir", bytes, modified }
export function mkdir(path: string): Promise<null>;
export function remove(path: string): Promise<null>;          // recursive for dirs
export function move(from: string, to: string): Promise<null>;
export function copy(from: string, to: string): Promise<null>;
export function exists(path: string): Promise<boolean>;

// tm:db — SQLite on the body's own files, anywhere under the sandbox root
export function open(path: string, opts?: { readonly?: boolean }): Promise<Database>;
export interface Database {
  query(sql: string, params?: unknown[]): Promise<Record<string, unknown>[]>;
  exec(sql: string, params?: unknown[]): Promise<{ changes: number }>;
  close(): Promise<null>;
}

// tm:data — engine-curated reads; engine DB schema stays private
export const vars: Record<string, string | number | boolean>; // frozen run-context snapshot (build_run_context, schedule.rs:914)
export const runId: string;
export function points(days?: number): Promise<{ balance: number; series: { day: string; delta: number; balance: number }[] }>;
export function occurrences(container: string, opts?: { limit?: number }): Promise<{ day: string; status: string }[]>;
export function goalProgress(template: string, days?: number): Promise<{ day: string; count: number; target: number; unit: "count" | "minutes"; status: string }[]>;
export function chastity(): Promise<{ locked: boolean; lockedAt: string | null }>;
export function today(): Promise<TodaySummary>;   // the engine's v2_summary shape, curated

// tm:agent
export function wake(message: string): Promise<null>;   // fire-and-forget queued agent turn
export function decide(req: DecisionRequest): Promise<Decision>;
```

`vars` is a frozen plain object baked into the run's `tm:data` synthetic
module at start (same values as `build_run_context`, `schedule.rs:914`).
`runId` identifies the run for files/DBs the body creates (the only
idempotency tooling — bodies namespace their own outputs by it, e.g.
`out/<runId>.json`).

**Widget handle** (`show`'s result — native object over the id):
`w.id`, `await w.done` (promise; `null` when removed), `w.state` (sync
getter over the worker-side snapshot cache), `w.set(patch)`, `w.on(event,
cb) → unsubscribe`, `await w.once(event)` (`null` when removed), `w.remove()`,
`w.save(name)` (voice round-trip, §4.5).

### 3.2 File-module resolution (the loader's non-`tm:` path) — **LANDED**

- Specifiers starting `./`/`../`/`/` resolve against
  `referrer.path()` (`src/module/loader/mod.rs:122`); bare specifiers
  resolve against the sandbox root. Every resolution goes through
  `bash::resolve_under(agent_dir, rel)` — traversal escapes are load
  errors, not panics. Extension optional: `.js` appended when missing.
- Reads happen synchronously on the worker thread via `std::fs` (module
  files are small; a run's loader only serves its own run).
- One `Module` per resolved path per run (cache), including across runs'
  distinct caches — module evaluation is per-run by construction: a fresh
  `Context` + loader per run means an imported module's top-level side
  effects re-run for every run that imports it. That is the contract.
- `import.meta` gets `path` (sandbox-relative) via `init_import_meta`.

### 3.3 `tm:db` — rusqlite, one engine per file (the journal rule)

- `open` is an op: `spawn_blocking` opens a `rusqlite::Connection` with
  `PRAGMA journal_mode = DELETE` **pinned** (the rollback-journal default;
  never WAL), stored in a per-run pool on the tokio side keyed by handle id;
  the body gets a native `Database` object whose methods dispatch ops
  referencing that id. `close` drops it.
- **Pool lifetime is tied to the run, not to `close()`** — a body that
  never calls `close` must not leak DELETE-mode connections and their
  file handles past the run. The pool lives dispatcher-side
  (`Mutex<HashMap<run_id, HashMap<handle_id, Connection>>>`), and
  `drop_run_dbs(run_id)` is called from **both** run-end paths:
  the worker thread's exit closure (`js/mod.rs:163-168` — natural
  settle and consumed-teardown) *and* directly inside
  `give_up_blocking` itself. The second call site is load-bearing: a
  worker parked in a synchronous loop never consumes `Teardown` and so
  never exits (§0/§2.2) — routing give-up's cleanup through the worker
  would leak DELETE-mode connections past run end exactly when the run
  misbehaved most. An in-flight query task holds its connection for the
  task's duration; that connection closes when the task finishes
  (bounded by op duration) — acceptable, and no connection outlives the
  run by more than one op.
- Paths are sandbox-rooted via `resolve_under`. `state_dir` is unreachable
  by construction (it lives outside `agent_data/`), so engine DBs
  (`schedule.db`, `economy.db`, `inventory.db`) cannot be opened — engine
  data crosses only through `tm:data`.
- **One-engine-per-file rule (documented in `docs/internal/data.md`):**
  the agent's bash `sqlite` builtin is Turso with the Memory backend — it
  loads the whole DB file per invocation and writes it back
  (`.sqlite_with_limits`, `bash.rs:165`). A WAL-mode DB written by another engine loses committed
  transactions when Turso snapshots only the main file. Therefore: every DB
  under the sandbox is opened by exactly one engine at a time, and
  `tm:db` pins `journal_mode=DELETE` so a Turso snapshot-restore round-trip
  and a rusqlite connection agree on the on-disk image. Bodies that want
  concurrency within a run share one `Database` handle.
- `activity.db` is the user-visible event stream, written by the app's
  rusqlite path (`log_activity`, `schedule.rs:160`; the file lives inside
  the sandbox root, `bash.rs:100-105`). The sandbox sqlite builtin may
  *read* it; agent-collected data must live in its own files.

**App-managed-path carve-outs (enforced, not advised).** Two things under
the sandbox root are app-owned and must survive arbitrary bodies — the
event stream and the app's own docs (which will include `tm.d.ts`
itself). The runtime *rejects* (not warns) these paths:

- `tm:fs` mutating ops — `writeText`/`writeBytes`/`appendText`/`mkdir`/
  `remove`/`move` (either end)/`copy` (destination) — refuse
  `activity.db` and everything under `docs/internal/`. Reads stay open
  (a raw byte read of a live DB can observe a mid-commit image; harmless
  to the DB itself — use `tm:db` readonly for coherent reads).
- `tm:db` refuses non-`readonly` opens of `activity.db`, and any open
  under `docs/internal/` (there are no DBs there).

**Threat model, stated once in `data.md`:** everything else under
`agent_data/` is the same trust level the bash sandbox already grants —
the agent can already overwrite any of those files through bashkit's
read-write `RealFs` (`bash.rs:144`), so `tm:fs` adds no new power. That
includes raw byte writes to a Turso/rusqlite DB file, which bypass
journaling entirely — the one-engine-per-file rule covers engines, not
`writeBytes("my.db", …)`. The contract for bodies: never touch a DB file
with two engines or with raw writes; the app's carve-outs above are
defense-in-depth for the files the *app* needs, not a sandbox boundary.

### 3.4 Cargo.toml — **LANDED**

```toml
boa_engine = { version = "0.22.0", default-features = false, features = ["annex-b"] }
boa_parser = "0.22.0"
boa_ast = "0.22.0"
boa_interner = "0.22.0"
# Direct dep for `futures_lite::future::block_on` in TmJobExecutor (the same
# approach boa's own SimpleJobExecutor uses internally). Already in the graph
# as a transitive dep; declared to pin it for our use.
futures-lite = "2.6"
```

All present in `src-tauri/Cargo.toml` (`:172-181`) since area A. Same
0.22 line as the parser crates. `boa_runtime` / `boa_wintertc` are **not**
added. Area E needs no new boa crates; rusqlite is already a dependency
(the engine's own DBs use it).

---

## 4. Work area C — runtime ↔ webview protocol — **LANDED** (`f1fe277`)

### 4.1 Rust → webview (Tauri events; payloads carry `run_id` + per-run `seq`)

| Event | Payload | Meaning |
| --- | --- | --- |
| `tm-run-started` | `{ run_id, kind: "routine"\|"task"\|"program"\|"screen", title, headless }` | a run context came up; renderers may attach |
| `tm-widget-op` | `{ run_id, seq, op: "add"\|"patch"\|"remove", id, record? }` | widget tree ops; `record = { id, type, props, state }` (Rust-validated); `patch` is the merged new props |
| `tm-audio-op` | `{ run_id, seq, op, handle, src?, args? }` | `prepare`, `play`, `pause`, `resume`, `stop`, `setVolume`, `setSpeed`, `seek`, `loopZone`, **`prepareDone`** (as-built addition — clears the audio chrome row) — driven by the webview audio manager |
| `tm-widget-request` | `{ run_id, widget_id, op: "save", name, req_id }` | script-initiated widget round-trip (voice save) |
| `tm-run-settled` | `{ run_id, ok, reason?, lines, balance }` | run finished/failed/abandoned. As-built addition: `lines`/`balance` ride the settle event so the session view renders its outcome screen without a second invoke. Exactly once per run, whatever way the worker ends: one that dies without reporting (engine error, panic) is reported by the thread owner (`worker::settle_unreported`) — a mounted view is never left waiting |
| `v2-notify` | `{ title, body }` | `notify()` — reused as-is (NoticeToasts already fronts it) |

Ordering, as built — **two streams, only one of them ordered.** `seq` is
a monotonic per-run counter (`RunShared::seq`; widget and audio ops share
it). `tm-widget-op` ops are emitted from worker-thread host fns
(`js/modules/ui.rs:120`, `:162`, `:313`, `:409`) — one emitting thread
per run, so that stream is serially ordered. `tm-audio-op` ops are **not**:
the dispatcher spawns one task per op (`spawn_dispatcher`,
`js/ops.rs:323-332`), and the emits happen on those tasks/threads —
`prepare` inside a `spawn_blocking` closure (`js/ops.rs:378`),
`prepareDone` (`:394`), `play` (`:427`), control ops (`:472`). `emit_seq`
takes the seq with `fetch_add` and emits as a separate step
(`js/ops.rs:153-160`), so when two ops for one run run concurrently
(`Promise.all([prepare(a), play(b)])`, or a play racing a chrome-strip
control) seq-assignment order need not match delivery order, and nothing
re-serializes cross-thread `AppHandle::emit` calls. Today this is
benign-by-luck: the audio manager applies whatever arrives and never
reads `seq` (`scriptHandle.ts:72` — payload-only), so nothing is dropped,
worst case a transiently mis-ordered control op.

`seq`'s safe job today is de-overlapping attach on the *widget* stream:
the renderer takes the snapshot's `seq` and drops live events with
`seq <= last` (`RunRenderer.apply` — events racing the snapshot reply).
The inverse race is closed too: an op the live listener applied *while*
a snapshot was in flight postdates that snapshot (seq order is the
worker's), so the re-seed replays it instead of wiping it — before, a
widget shown in that window vanished for good. A refused attach (the
worker not reaching its loop inside the 2 s, a run already gone) is
retried with backoff while a view is mounted, and its reason surfaces on
the Stage (`getAttachError`) instead of an empty placeholder.
That guard is only sound because the widget stream has one emitting
thread; a *forward* gap (3 → 7) is an emitter bug, not something
renderers paper over — no resync path exists or is planned.

**Phase 3 makes audio ordering real, then guards it — in that order:**

1. **Single ordered emit point per run.** Route every `tm-audio-op`
   emission through the worker: dispatcher tasks send a
   `WorkerMsg::EmitAudioOp { payload }` instead of calling `emit_seq`;
   the worker assigns the seq and emits on its own thread, in
   message-processing order (the mpsc channel linearizes the sends).
   Both streams then share one emitting thread per run — seq assignment
   and `AppHandle::emit` happen in the same order, so delivery order
   equals seq order. (`tm-run-started` is already worker-emitted
   (`js/worker.rs:180`), as is natural settle (`emit_settled` in
   `settle()`); the give-up settle emit (`js/mod.rs:506`) is
   manager-side but terminal — give-up marks the run reported before
   the worker can emit anything else (`js/mod.rs:213`).)
2. **Then** add the `seq <= last` guard to the audio manager (which
   phase 3 rewrites anyway) — dropping stale overlap is safe only once
   (1) guarantees no live event can arrive behind a higher seq.

### 4.2 Webview → Rust (invoke commands, registered in `lib.rs`)

| Command | Payload | Meaning |
| --- | --- | --- |
| `tm_attach_run` | `run_id` | → `Snapshot { seq, records, audio }` for late attach (session open, screen navigation, program overlay); the worker replies via a oneshot (`js/mod.rs:299`) |
| `tm_widget_event` | `{ run_id, widget_id, event, payload }` | widget event → run store (queues/resolves `once`, fans to `on`) |
| `tm_widget_state` | `{ run_id, widget_id, state }` | script-visible state snapshot → worker cache (`w.state`) |
| `tm_widget_done` | `{ run_id, widget_id, value }` | widget completion → resolves `w.done` |
| `tm_audio_event` | `{ run_id, handle, event: "started"\|"ended"\|"error"\|"node"\|"position", position?, name? }` | audio manager reports; `started` resolves a pending play through the dispatcher-side registry (`js/mod.rs:264`), the rest update caches and settle `end`/`mark`/`zone` promises |
| `tm_audio_control` | `{ run_id, handle, op, name?, value?, n? }` | **as-built addition** — the chrome strip's pause/resume/stop/seek/loopZone route through Rust so `end` settles exactly like the script's own ops |
| `tm_widget_result` | `{ run_id, req_id, ok: true, path }\|{ ok: false, error }` | answers `tm-widget-request` |
| `tm_give_up` | `run_id` | teardown + engine fail path (replaces the frontend's old `failRun`); runs `fail_run_inner` via `spawn_blocking` and emits the settle event itself |
| `tm_teardown_run` | `run_id` | **as-built addition** — teardown without an engine fail (navigation away from a live run); the worker reports `tm-run-settled { ok: false, reason: "torn down" }` unless something already settled |

### 4.3 Stage host (webview) — as built, one layout change pending (§5)

`src/widgets/stage.tsx` is a dumb renderer: it subscribes to the per-run
`RunRenderer` store (`src/lib/runtime/runRenderer.ts`, fed by
`tm-widget-op`/`tm_attach_run`) and renders records in creation order,
each wrapped in the per-widget error boundary. `WidgetControl`
(`registry.tsx:52`) is thin invokes of `tm_widget_state`/`tm_widget_done`/
`tm_widget_event` plus `observeAudio` into the audio manager. Placement
still applies the 6×6 grid (`stage.tsx:35-50`, `AREA_PRESET_RECTS` at
`:36-43`) — the flow layout lands with §5. `ScriptSessionView.tsx`
consumes `tm-run-started`/`tm-run-settled` (with `lines`/`balance`),
attaches via `tm_attach_run`, gives up via `tm_give_up`, and tears down on
navigation via `tm_teardown_run`.

### 4.4 Audio (webview playback, Rust-owned API + timing truth) — as built

- The rewritten `scriptHandle.ts` keeps the manifest pipeline
  (`manifest_status` → `render_manifest` → `read_manifest`, import
  splicing, `ManifestPlayer` walk, nominal positions) and the chrome rows.
  It is driven by `tm-audio-op` events instead of bridge RPCs, and reports
  back via `tm_audio_event` (position feed, node crossings,
  started/ended); the chrome controls go through `tm_audio_control`.
- Rust holds the handle table: `play` resolves the script's promise when
  the webview reports `started` (pending-start registry, `js/mod.rs:264`)
  or immediately headless; `end`/`mark`/`zone` promises settle on Rust's
  receipt of `ended`/`node`; `position`/`duration`/`playing` getters read
  the worker-side cache. `timeUntil` computes from the ported nominal math
  (`js/audio.rs`) against the cached position.
- **Erratum, found by cold review and fixed this pass:** the landed
  manager never reported *natural* audio end — `finishEntry` destroyed
  the player and dropped the chrome row without invoking anything (only
  `started`/`error`/`node`/`position` were reported), so on attached runs
  `await handle.end` parked forever, the run never settled without user
  give-up, and the worker cache stayed `Phase::Playing` with frozen
  getters. The suite missed it because every end-settling test is
  headless (nominal clock / stop / error paths — `js/tests.rs`).
  `finishEntry` now invokes `tm_audio_event {event: "ended", position}`;
  the worker's `end_settled` guard makes the error-path follow-up a
  no-op, and a Rust-initiated `stop` echoing `ended` back is likewise
  absorbed. Residual gap, stated plainly: **no automated test covers
  attached natural end** (it needs a live webview) — verified this pass
  by typecheck (`bunx tsc --noEmit`, exit 0) and code-path reading only;
  phase 3's audio-manager rewrite should add a seam for it. Same pass,
  same area: `ensure_manifest`'s `Box::leak` of the src string was
  unconditional (leaking on every fresh-manifest prepare/play); it now
  leaks only in the render branch — fresh playback allocates nothing
  (stay-mounted screens loop audio; `js/ops.rs:592` region).
- **Headless audio** (no webview): **prerendered-only — headless never
  renders.** `prepare`/`play` go through the same `ensure_manifest`
  freshness gate as attached runs (`ensure_manifest`, `js/ops.rs:561`);
  when the manifest is
  stale and there is no app handle, the op *fails* with
  ``audio script `…` has no fresh render (headless run — no engine to
  render it)`` (`js/ops.rs:594-601`) — headless runs play only manifests
  already rendered by an earlier attached session or the user. With a
  fresh render, `end` resolves after the manifest's nominal duration on
  the same debug-time-aware sliced deadline `wait` uses; marks/zones
  resolve when the nominal clock crosses their offsets; `pause`/`seek`
  etc. adjust the nominal clock. Silent by definition. `attached`
  (`tm:ui`) tells bodies which world they are in — and bodies that must
  render new audio headlessly should `fail()` with a clear reason
  instead. **Phase J consequence:** cold-path auto-started runs must not
  depend on rendering audio that was never rendered before; the body
  sees the op error above.
- **Attached-but-unviewed runs — hole in the landed wiring, closed by
  a phase-3 rule that phases D and J depend on.** Today `RunAudio`
  exists only under `ScriptSessionView` (`ScriptSessionView.tsx:266`;
  `stage.tsx:141` observes into it), and `play`'s promise resolves only
  when that mounted manager reports `started` (pending-start registry,
  `js/mod.rs:264-275`). Nothing harmful can happen now because
  navigation tears an unsettled run down (`ScriptSessionView.tsx:107-110`
  → `tm_teardown_run`). But §8's backgrounded attached auto-starts and
  §6's action-fired programs (chrome pill until opened) create attached
  runs with no mounted audio manager: nothing reports `started`, the
  play promise parks, and the pending-start entry leaks process-globally
  (only a `started` report removes it, `js/mod.rs:395-411`). Phase 3
  adds a **per-run audio-sink registration**: the audio manager invokes
  `tm_audio_attach(run_id)` on mount and `tm_audio_detach` on unmount;
  `AudioPlay` takes the real-webview path only when a sink is
  registered — otherwise it resolves immediately on the **nominal
  clock, exactly like headless** (a handle that started nominal stays
  nominal for its lifetime; plays issued after a sink attaches go
  real). Teardown and `give_up_blocking` also purge the run's
  pending-start entries. Phase 4 (programs) and phase J (auto-start)
  are blocked on this rule landing first.

### 4.5 Voice save round-trip — as built

`w.save(name)` → op → `tm-widget-request` → the mounted voice widget
component encodes + writes via the existing recorder path
(`src/widgets/voiceRecording.ts`) → `tm_widget_result` → Rust resolves the
script promise with the sandbox-relative path. Headless: rejects ("no live
voice widget — headless run").

---

## 5. Work area D — flow layout + new widgets

### 5.1 Layout model

One layout: a **vertical flow of self-sizing blocks** in a scroll
container. `show()` appends a block (full width, content height, creation
order); `hide`/`w.remove` removes it. The 6×6 grid, `area` prop, `z` prop,
`AREA_PRESET_RECTS`, and per-type `layout` defaults all die. Post-B these
live at: `src/widgets/stage.tsx:35-50` (grid tracks) with
`AREA_PRESET_RECTS` at `:36-43`, and Rust-side
`js/widgets.rs` — the `area` docs at `:14`, `layout_defaults` at `:98`,
framework-prop fields/validation at `:125-189`; `src/widgets/registry.tsx`
keeps the dead `AreaPreset`/`AreaRect`/`Area` types to delete.

### 5.2 The `stack` widget (replaces overlay/grid)

```ts
{ type: "stack",
  children: [ /* ChildSpec, in z order: later = on top */ ],
  minH?: number,          // px lower bound; default 0
  gap?: number }
```

`ChildSpec`:

```ts
{ place: "fill" | "center" | "top" | "bottom" | "left" | "right"
        | "topLeft" | "topRight" | "bottomLeft" | "bottomRight"
        | { align?: "start" | "center" | "end",   // both axes, default center
            inset?: number | { t?, r?, b?, l? },  // px padding from the stack edge
            pad?: number | { t?, r?, b?, l? } },  // px sizing shrink inside the place
  widget: { type: string, /* per-type props, no layout keys */ } }
```

Rules (implemented in the React component, validated in `js/widgets.rs`):

- The stack is `position: relative`; children are `absolute` per `place`.
- Stack height = `max(minH, tallest non-fill child)`; width = flow width.
  `fill` children stretch to the stack's box (a stack of only `fill`
  children needs `minH`). Nesting arbitrary — a child widget may itself be
  a `stack`.
- The old full-bleed pattern is `{ place: "fill", widget: { type: "media", … } }`
  with content children after it.

Child widget specs use the same per-type props as `show`; `stack`
validates each child through the shared validator. The stack is for visual
composition only: children do not get script addresses (no `w.done`, no
events surface from them), and a child `id` is a React key, not a stage
id. Scripts that need to talk to a widget `show` it at top level (or in
another stack-free block) — one widget-addressing model, no shadow
namespace.

### 5.3 New widgets

| Type | Props | `w.done` | Events |
| --- | --- | --- | --- |
| `progress` | `value` (0..1), `label?`, `tone?` (`info/warn/danger/success`), `striped?` (bool) | never (until removed → `null`) | — ; state `{ value }`, updatable via `w.set({ value })` |
| `stat` | `rows: { label, value, hint? }[]`, `title?` | `true` on mount (like `text`) | — ; `w.set` swaps rows |
| `chart` | `kind: "sparkline" \| "bars"`, `data: number[]`, `min?`, `max?`, `label?`, `tone?` | never (until removed → `null`) | — ; state `{ data }`, `w.set({ data })` re-renders |

### 5.4 Adaptations

- `media` loses `layout: { area: "full", z: -1 }` — it is a normal block;
  full-bleed via `stack`. It gains an explicit `h` (px) option for direct
  block use.
- `beatmeter` loses its bottom-row default; it is a thin full-width strip
  block, or a `place: "bottom"` child inside a stack.
- All per-type validators move verbatim into `js/widgets.rs` (minus
  `area`/`z`); the webview registry keeps only components + defensive
  defaults.

---

## 6. Work area E — programs (`js/*.js`) and the `js {src}` action

Naming: TTS audio keeps the word *script* (`script` action,
`ScriptSessionView`). The new general-JS feature is a **program**:
`js/<name>.js`, comment front-matter, grammar keys: `title` (required) —
nothing else (validator errors on `schedule`/`success`/`failure`/
`timeframe`/`cooldown`/`limit`: programs have no scheduling and no
actions; scheduling is routines). The action is
`{ "type": "js", "src": "js/night-check.js" }` alongside the inline
actions (which stay).

- `format.rs`: `parse_program` (front-matter + verbatim module body),
  `Action::Js { src }` on the existing enum (`format.rs:552` — today's
  arms: Agent, Exemption, Notification, Points, Roulette, Script, Task),
  validator reference checks (`js` → existing file).
  `schedule.rs::execute_action` (`schedule.rs:246`) gains the `Action::Js`
  arm: it enqueues a run via `state.js.start(...)` fire-and-forget (like
  `Action::Agent`'s detach, `schedule.rs:286-296`) and returns
  `"program started: <src>"`; activity feature `program`.
- On demand: Today gains a **Programs** section listing `js/*.js` (parse
  for titles/diags) with a Run button → invoke `run_program(path)` →
  `state.js.start(StartSpec::Program { … }, Attached)`.
- Rendering: programs use the same Stage. A user-started program opens the
  generic run view (same Stage surface as the session runner minus the
  occurrence chrome). An action-fired attached program shows a chrome pill
  ("program running") that opens the same view; `tm-run-settled` dismisses
  it. Headless: runs degraded (§8), outcome logged + notified.
- Settle: success/failure is log-only (`log_activity("program", "done"|"fail", …)`)
  — no actions to fire.

`StartSpec` (as built, `js/mod.rs:47`) carries `kind: RunKind`, `run_id`,
`title`, `body`, `entry_path`, `vars`, `mode`, `body_first_line`. Area E
adds `RunKind::Program` and area F `RunKind::Screen` (`js/ops.rs:46`, with
`as_str` arms for the `tm-run-started` payload). The engine settle
callback (`engine_settle`, `js/worker.rs:318`) today unconditionally takes
the session path (`finish_run_inner`/`fail_run_inner`); with the new kinds
it grows a `RunKind` switch — programs log
(`log_activity("program", "done"|"fail", …)`), screens record nothing.

---

## 7. Work area F — screens (`screens/*.js`)

A screen is the same grammar and widgets run as a **stay-mounted run
context** that renders fresh on open, never resolves, and is town down on
navigation.

- Files: `screens/<name>.js`; front-matter requires `title`, forbids
  everything else. No JSON screen specs, no `tm.entry`, no occurrence, no
  timeframe, no success/failure — `parse_screen` in `format.rs` enforces
  it.
- Open: the frontend (Today's Screens section or a saved favorite)
  navigates to `ScreenView`, which invokes `open_screen(path)` → Rust
  starts a run context (`kind: "screen"`, run id
  `screen:<path>:<nonce>`, always Attached — screens are a UI concept) and
  returns `run_id`; `tm_attach_run` + the event stream render it. The
  script runs **locally** (the app executes the file; the agent is not
  involved at open time).
- Body shape: `show` blocks, then loop on widget events —
  `while (true) { const pick = await w.once("pick"); … }` — never
  resolving. Teardown on navigation (or app close) drops the context
  (`tm_teardown_run` — the command already exists, §4.2);
  nothing is recorded as success/failure. `wait` keeps working; screens
  poll engine data through `tm:data` + `wait` if they want live-ish
  updates.
- Simultaneity: any number of screen contexts alongside session/program
  runs (one thread each, §2). The router keeps one *mounted* screen at a
  time (navigating between screens tears the old one down first).
- Engine data (points series, occurrence history, chastity, goal progress)
  reaches screens only via `tm:data` builtins — the engine DB schema stays
  private (§3.1).

---

## 8. Work area G — headless runs

- `RunMode::Headless` = the manager was built without an `AppHandle`
  (`js::Runtime::new_headless(data_dir)`, `js/ops.rs:38`), used from the
  Android cold path (`agent_wakes.rs:785` pattern). Everything
  engine-side (rusqlite stores, bash sandbox-less file ops, render
  pipeline, providers) already works off plain paths — the headless agent
  runtime proves it. The degrade rules below **landed with areas A+B**
  (tests: `js/tests.rs:238` stub handle, `:263` attached-only ops,
  `:451`/`:475` nominal-clock audio); what remains for area J is the
  *scheduling* policy (below).
- Degrade rules (uniform, documented in `tm.d.ts` + `runtime-api.md`):
  - `show` resolves to a **stub handle for an already-gone widget**:
    `w.done` and `w.once(event)` resolve `null` immediately, `w.state` is
    the initial snapshot, `w.set`/`w.on`/`w.remove`/`w.save` are no-ops
    (`save` rejects). This is the widget-store's existing
    removal-settles-null semantics — a headless run is simply one where
    every widget is born removed (`js/modules/ui.rs:181`). Bodies branch
    on `tm:ui.attached`.
  - `hide`/`notify` (toast part) no-op; `notify` still logs activity.
  - audio goes to the silent nominal clock (§4.4).
  - everything else (`wait`, `log`, `tm:fs`, `tm:db`, `tm:data`,
    `tm.agent.*`) works identically.
- Auto-start policy for **scheduled** routines: when reconcile opens a
  pending scheduled occurrence's window, the engine starts the run in the
  runtime in the current mode (Attached when the app process lives — even
  backgrounded; Headless in the cold path). Foregrounded runs surface via
  `tm-run-started` (the frontend opens the session surface, precedent:
  `v2-autoplay`, `schedule.rs:275`); backgrounded attached runs render
  invisibly (interactive widgets sit until the timeframe lapses them —
  today's occurrence-window semantics, unchanged; audio in such runs
  takes the nominal-clock path while no audio sink is mounted — §4.4's
  phase-3 rule, which this phase depends on); cold runs execute
  headlessly. On-demand routines stay user-started. This is a deliberate
  behavior change (scheduled routines now execute on schedule) — called
  out in FORMAT.md.
- Android cold triggering: the `agent_wakes` alarm machinery generalizes —
  `reschedule` also arms alarms for pending scheduled routine occurrences
  (same request-code space extension, same rate ledger); on fire, the live
  path reconciles + auto-starts, the cold path runs
  `headless_due_pass(data_dir)` (reconcile + start due occurrences
  headlessly, bounded by the same 30-min wait pattern).

---

## 9. Work areas H–J — habits→tasks, chastity chip, agent ops

### 9.1 Habits fold into task templates (`tasks/*.js`)

Grammar (front-matter, parsed by `parse_task` — `format.rs:1092`):

```
/*---
title: Cold shower
goal:
  every: day            # recurrence unit; only "day" exists for now
  type: min             # min = reach the goal; max = stay under it
  count: 3              # OR minutes: 40 — mutually exclusive with count
success: …
failure: …
---*/
<optional module body>
```

Rules:

- A template with `goal` and **no body** → the zero-friction do-surface:
  Today renders a log button (count goals) / a minutes prompt (minutes
  goals) — today's habit-card UX (`v2_habit_log` flow, `schedule.rs:1622`)
  reimplemented on `v2_goal_log`.
- A template with `goal` **and** a body → running the session marks
  progress on completion: count goals +1 per completed run; minutes goals
  + elapsed run minutes (`resolved − started`, clamped 1..=1440). Both
  surfaces just mark progress; the accounting is engine-side.
- `task {template}` actions on a goal template are a validator error (a
  file wears one hat; `tasks/*.js` is the type that wears both).
- Engine: `goal_days (template TEXT, day TEXT, count INTEGER, status
  TEXT, PRIMARY KEY(template, day))` replaces `habit_days` (schema in
  `ensure_schema`, `schedule.rs:62`/`:87`; no migration — clean slate).
  Accounting ported from `habit_log_inner`/`habit_day_resolve`
  (`schedule.rs:1642`, `:737`): max-type breach (`count > target` at log
  time) fails immediately; min-type success fires the moment the target is
  reached; **lazy day-end evaluation** in reconcile: an open `goal_day`
  from a previous local day resolves success (min: reached; max: not
  exceeded) or failure; minutes accumulate per log (1..=1440 per call).
- Streak protection: an active exemption suppresses the day-end failure →
  status `exempt` (streak-neutral, like `lapsed-exempt` today,
  `schedule.rs:692`). `format::Scope::Habits` dies (`format.rs:537`); the
  exemption grammar takes `routines | tasks | all` (validators suggest
  `tasks` for `habits`).
- Frontend: `HabitCard`/`HabitDetail`/`v2_habit_log` (`schedule.rs:1622`)/
  `v2_habit_history` (`schedule.rs:1769`) are replaced by goal-aware
  `TaskCard` variants; `habits/*.md` parsing (`parse_habit`,
  `format.rs:985`), the `habits/` seed dir, habit validators, and the
  Today habit machinery (`TodayView.tsx:45-83`, the `habitLog`/
  `fetchHabitDetail` flow) are deleted. `build_run_context`
  (`schedule.rs:921`) gains goal-template stats (`streak` over
  `goal_days`).
- `tm:data.goalProgress` exposes the history to bodies/screens.

### 9.2 Chastity app-level surface

- A header chip in `AppShell` + a Today card: lock icon, "Locked · 3d 4h"
  (from `locked_at`) or "Unlocked", reading `get_chastity_state`
  (`chastity.rs:190`). `chastity_lock`/`chastity_unlock` (and the lock
  widget's transitions) emit a new `chastity-changed` event; the chip also
  refreshes on `v2-reconciled`. Clicking opens a popover with the state and
  the existing unlock path; locking stays user-only (widget/settings), the
  agent still cannot lock (`chastity.md` contract unchanged). `tm:data.chastity`
  exposes `{ locked, lockedAt }` — the hidden code never crosses to bodies.

### 9.3 Agent ops (`tm:agent`)

- `wake(message)`: routes through the existing `AGENT_WAKE` hook
  (`schedule.rs:215`, `register_agent_wake` at `:220`) — the `agent
  {message}` action's queue, fire-and-forget, one line of code behind the
  host fn.
  Headless: enqueues on the headless agent runtime (cold path builds one
  anyway); if none exists, rejects with a clear message.
- `decide(req)`: cheap constrained classifier over
  `providers::ModelHandle::completion` (`providers.rs:114`) with a new
  settings slot `"decide"` falling back to `"main"` (`config_for`,
  `providers.rs:128`). Request/response:

```ts
type DecisionRequest =
  | { kind: "classify", labels: string[], context: string }
  | { kind: "route",    options: string[], context: string }
  | { kind: "yesno",    question: string,  context: string }
  | { kind: "probability", statement: string, context: string };

type Decision = {
  kind: string;
  label?: string;        // classify/route: the chosen label/option
  yes?: boolean;         // yesno
  p?: number;            // probability: 0..1
  confidence: number;    // 0..1
  source: "model" | "local";  // local = deterministic fallback
};
```

  Implementation: one non-streaming completion, temperature 0, tight
  system prompt demanding strict JSON of that shape; parse + clamp +
  validate (label ∈ labels, etc.). **Local fallback when no model/key or
  any error: deterministic constants, no scoring machinery** (cut from
  an earlier draft's keyword-overlap scorer — a fallback's only honest
  signal is its source): classify/route → first label/option;
  `yesno` → `yes: false`; `probability` → `p: 0.5`; always
  `confidence: 0` and `source: "local"` so bodies can distrust it.
  Full mid-session `agent.ask` stays out of scope.

---

## 10. Work area K — docs & lockstep surfaces

- **`tm.d.ts` is THE agent-facing API reference** — the typed contract of
  the `tm:` modules. Lives at `src-tauri/internal-docs/tm.d.ts`, seeded to
  `agent_data/docs/internal/tm.d.ts` by `seed_internal_docs` (`bash.rs:621`
  — add the entry; it overwrites on app updates like the other internal
  docs). **Note:** the docs are currently *stale relative to the landed
  runtime* — `internal-docs/runtime-api.md` still documents the deleted
  `(async (tm) => {…})` wrapper and ambient `tm` object, and FORMAT.md
  still opens with "# Feature Format v3"; this phase is what brings every
  surface back in lockstep, so it must not be deferred past the phases
  that change authoring (phases 4–7). Until this phase ships `tm.d.ts`,
  nothing agent-facing may reference `docs/internal/tm.d.ts` (phase B's
  `examples/routine.js` briefly did — fixed to name it as forthcoming
  rather than existing). Sketch (abridged; the shipped file
  is complete and comment-annotated):

```ts
// tm:ui
declare module "tm:ui" {
  export function wait(seconds: number): Promise<null>;
  export function show(id: string, props: WidgetProps): Promise<WidgetHandle>;
  export function hide(target: string | WidgetHandle): Promise<null>;
  export function notify(text: string): Promise<null>;
  export function fail(reason: string): never;   // throws (sync) — rejects the module
  export function log(feature: string, action: string, details?: unknown): Promise<null>;
  export const attached: boolean;
}
declare module "tm:audio" { /* prepare, play, AudioHandle (§3.1) */ }
declare module "tm:fs"    { /* readText … exists (§3.1) */ }
declare module "tm:db"    { /* open, Database.query/exec/close (§3.1) */ }
declare module "tm:data"  { /* vars, runId, points, occurrences, goalProgress, chastity, today */ }
declare module "tm:agent" { /* wake, decide, DecisionRequest/Decision (§9.3) */ }
// + WidgetProps/WidgetHandle unions for every widget type incl. stack/progress/stat/chart
```

- `internal-docs/runtime-api.md` rewritten around the module imports (no
  ambient `tm`, no iframe) and states the execution contract explicitly:
  bodies are ES modules with top-level `await`, **strict mode** (§2.4),
  errors report file-absolute lines, `fail()` throws. `internal-docs/
  data.md` gains the one-engine-per-file / journal-mode rules, the
  app-managed-path carve-outs + threat model (§3.3), and "activity.db is
  read-only to you"; `internal-docs/feature-files.md` gains programs,
  screens, and the goal grammar; a new short
  `internal-docs/screens-programs.md` can fold into feature-files instead
  — one place, no duplication.
- **FORMAT.md**: rewritten to describe capability, never version labels —
  "format v3" language and version talk die everywhere; compatibility is
  mechanical via the manifest's `min_app_version`. §3 (JS runtime
  contract) is replaced by the `tm:` module reference (pointing at
  `docs/internal/tm.d.ts` as the typed source, strict mode named);
  §4 containers gain `js/*.js` + `screens/*.js` + the `goal` keys; habits
  section is deleted.
- `examples/`: `routine.js` rewritten with `import { show, wait, … } from
  "tm:ui"`; add `examples/program.js`, `examples/screen.js`,
  `examples/task-goal.js`, `examples/task-goal-time.js`; delete
  `habit.md`/`habit-time.md`; `bash.rs:559` seeding list updated to match.
- `tools/framework-cli`: `validate.ts` mirrors the grammar deltas
  (js/screens containers, `goal` keys, `Action::Js`, `Scope` without
  `habits`, module-body offset change); `lint.ts` allows the new dirs and
  keeps forbidding `docs/internal/**`. The CLI does not syntax-check JS
  bodies (no JS parser — unchanged); the app's boa validator is
  authoritative.
- Grammar docs never name phases/stages or version numbers — capability
  language only.

---

## 11. Build order

Phases land in order; each phase leaves `cargo test --manifest-path
src-tauri/Cargo.toml` and `bun run build` green. Later phases must not
re-litigate earlier ones. Phase letters are *sequence labels*; the
sections each phase implements are the `§` references in its entry (the
work-area letters in §2–§10 headings group by topic and do not match
phase letters one-to-one — cite `§` sections, not letters, when in
doubt).

1. **A — runtime core (headless-first). — LANDED (`f1fe277`)** Cargo
   deps; `js/` skeleton (mod/worker/executor/loader/ops); `tm:ui`
   (wait/show/hide/headless rules/log/notify/fail) + `tm:data`
   (vars/runId); runtime-core tests — 20 `#[test]` fns in `js/tests.rs`
   plus 5 widget-validator tests in `js/widgets.rs` (25 in the `js::`
   module: TLA modules, wait ordering incl. the debug-time skip, headless
   stub handles, first-wins `fail`, per-run file imports, error-line
   remap, SAB/Atomics removal — the last added with the §0 hazard
   closure). The debug-clock test serialization with schedule tests
   landed as `361da27`.
2. **B — sessions move onto it. — LANDED (`f1fe277`)** Full widget-handle
   surface; `js/store.rs` + `js/widgets.rs` (all validators ported);
   event/commands protocol (§4.1–4.2 incl. the as-built additions);
   `v2_start_run` starts the run Rust-side (`schedule.rs:1150` — the
   body/vars never cross to the webview); ScriptSessionView + Stage
   rewrite; audio manager rewrite incl. the headless nominal clock (§4.4 —
   pulled forward from J, done here); voice save round-trip;
   `check_js_syntax` switched to module-goal with the §2.4 offset in the
   same commit; `bridge.ts`, `routineRuntime.ts`, the iframe path, and the
   webview `WidgetStore` deleted; examples rewritten to `tm:` imports.
3. **C — flow layout + widgets (+ runtime correctness).** Flow Stage;
   `stack` (+child placement props); `progress`/`stat`/`chart`; delete
   `area`/`z` everywhere (`stage.tsx:35-50`, `js/widgets.rs:14`/`:98`/
   `:125-189`, `registry.tsx` area types); media/beatmeter adaptation.
   Correctness cluster, in order: (a) ordered audio emit point (§4.1 —
   worker-route every `tm-audio-op` emit) **then** the audio-manager
   `seq` guard; (b) per-run audio-sink registration + nominal-clock
   fallback for attached-but-unviewed runs + pending-start purge on
   teardown/give-up (§4.4 — phases 4 and J are blocked on this); (c)
   the `fail_run_inner` status-guard closing the give-up/settle
   double-fire race (§2.2); (d) an attached-natural-end test seam if
   the audio-manager rewrite offers one (§4.4 erratum). Rust validators
   for the new types (`js/widgets.rs`).
4. **D — programs + `js` action.** Grammar (`parse_program`, `Action::Js`
   on `format.rs:552`), `run_program`, Today Programs section, run pill +
   generic run view, `Action::Js` (fire-and-forget); `RunKind::Program` +
   the `engine_settle` switch arm (`js/worker.rs:318`) — routed through
   the phase-3 guarded engine paths (§2.2). Blocked on phase 3(b):
   programs run attached-but-unviewed until opened (§4.4).
5. **E — `tm:fs` + `tm:db` + full `tm:data`.** File APIs on the landed
   bytes side-channel (§3 — envelope already exists; add a
   `writeBytes`/`readBytes` round-trip test, binary-identical; and the
   §3.3 carve-outs: every mutating op on
   `activity.db`/`docs/internal/**` rejects, `tm:db` readonly-only on
   `activity.db`); rusqlite pool + journal pinning (§3.3);
   `points`/`occurrences`/`chastity`/`today` on `tm:data`
   (`js/modules/data.rs`). `goalProgress` lands with G (it needs the
   `goal_days` schema). `data.md` rules.
6. **F — screens.** `parse_screen`, `open_screen`, ScreenView, teardown-on-
   navigation (`tm_teardown_run` — the command already exists), `RunKind::
   Screen`, simultaneous contexts smoke test (screen + session).
7. **G — habits fold into tasks.** `goal` grammar + `goal_days` + day-end
   reconcile + log commands + Today cards merge; delete habits parsing
   (`format.rs:985`), commands (`schedule.rs:1622`/`:1769`), cards,
   `Scope::Habits` (`format.rs:537`); `tm:data.goalProgress`.
8. **H — chastity chip.** `chastity-changed` event + chip/card (§9.2).
9. **I — agent ops.** `tm:agent.wake` + `decide` (provider slot, JSON
   constraint, local fallback) + tests with a stub provider.
10. **J — headless + auto-start.** `RunMode` plumbing through reconcile;
    routine auto-start policy; generalized alarms + `headless_due_pass`
    (Android). (The headless UI degrade rules and nominal-clock audio
    playback landed in A/B, but headless audio is **prerendered-only**
    — §4.4 — so the auto-start policy must not assume fresh renders;
    the scheduling machinery itself is this phase's work.)
11. **K — docs lockstep.** `tm.d.ts`, FORMAT.md rewrite (the "v3" title
    dies), internal-docs (runtime-api.md is stale — §10), examples,
    framework-cli mirror (`tools/framework-cli/src/validate.ts`,
    `lint.ts`), seeding lists — one phase so the surfaces cannot drift
    apart.

Deletions happen in the phase that obsoletes them (B deleted the iframe;
G deletes habits) — no compat shims anywhere.
