# train-me overhaul — implementation design

This document is the implementation contract for the agreed overhaul. Every
builder works from it phase by phase. Ground rules: breaking changes are
fine (nothing shipped must be preserved), delete dead code instead of
shimming it, and the Rust parser (`src-tauri/src/format.rs`) is the single
source of truth for the feature-file grammar — the framework CLI mirror
(`tools/framework-cli`) follows it, never the other way around.

Line references below were verified against the working tree during the
design pass (commit `e964828`). boa API facts were verified against the
vendored 0.22.0 sources under
`~/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f/`.

---

## 0. Verified facts this design stands on

Everything in this section was read from the tree or the vendored crates
during the design pass; later phases do not need to re-derive them.

**boa 0.22 (vendored at `~/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f/boa_engine-0.22.0`):**

- `JobExecutor` trait (`src/job.rs:795`): `enqueue_job(self: Rc<Self>, job: Job, context: &mut Context)`, `run_jobs(self: Rc<Self>, context: &mut Context) -> JsResult<()>`, overridable `run_jobs_async`. Implementors are `Rc`-held and set via `ContextBuilder::job_executor(Rc<Q>)` (`src/context/mod.rs:1151`).
- `Job` enum (`src/job.rs:709`): `PromiseJob`, `AsyncJob(NativeAsyncJob)`, `TimeoutJob`, `IntervalJob`, `GenericJob`, plus a finalization-registry job. `NativeJob::new(FnOnce(&mut Context) -> JsResult<JsValue>)` (`src/job.rs:73`) — the shape we resolve host-op completions with.
- `ModuleLoader` trait (`src/module/loader/mod.rs:148`): one async method `load_imported_module(self: Rc<Self>, referrer: Referrer, request: ModuleRequest, context: &RefCell<&mut Context>) -> JsResult<Module>`, plus optional `init_import_meta`. `Referrer` is `Module(Module) | Realm(Realm) | Script(Script)` and carries `path()` (`src/module/loader/mod.rs:113`). `ModuleRequest::specifier()` is a `JsString`.
- `Module::parse(src: Source, realm: Option<Realm>, context) -> JsResult<Self>` (`src/module/mod.rs:272`) parses **module-goal** source; top-level `await` is real — `SourceTextModule` carries `has_tla` and the full async-evaluation machinery (`src/module/source.rs:1348`, `:459`, `:1111`).
- `Module::evaluate(&self, context) -> JsResult<JsPromise>` (`src/module/mod.rs:581`) — a module with TLA settles through the returned promise; `Module::load(context) -> JsPromise` loads the import graph first, `Module::link(context) -> JsResult<()>` links.
- `Module::synthetic(export_names: &[JsString], evaluation_steps: SyntheticModuleInitializer, path: Option<PathBuf>, realm: Option<Realm>, context) -> Self` (`src/module/mod.rs:306`); the initializer is `Fn(&SyntheticModule, &T, &mut Context) -> JsResult<()> + Copy` with `T: Trace` captures and calls `synthetic.set_export(name, value)` (`src/module/synthetic.rs:201`, `:95`).
- `JsPromise::new_pending(context) -> (Self, ResolvingFunctions)` (`src/object/builtins/jspromise.rs:219`), `resolve`/`reject`/`state`/`then` all present.
- `JsValue::from_json(&serde_json::Value, context)` and `JsValue::to_json(context)` (`src/value/conversions/serde_json.rs:40`, `:115`) — the JSON boundary for op args/results (JSON-typed only — bytes go the side-channel, below).
- `Source::from_bytes(bytes)` and `Source::from_reader(reader, path: Option<&Path>)` (`boa_parser-0.22.0/src/source/mod.rs:39`, `:115`) — the entry module gets its file path via `from_reader`.
- boa features (`boa_engine-0.22.0/Cargo.toml`): default = `float16, xsum, temporal`. We take `default-features = false` plus `annex-b` (legacy regex/html-comment syntax authors may use); Temporal is dropped to save compile time. Relax later if a body needs it.
- No engine-side `setTimeout` in `boa_engine` core (that lives in `boa_wintertc`/`boa_runtime`, which we do **not** add). Core *does* enqueue `TimeoutJob`s from `Atomics.waitAsync` with a timeout (`src/builtins/atomics/futex.rs:562`, enqueued at `:594`) — dropping the `TimeoutJob`/`IntervalJob` executor arms is panic-safe but means such promises silently never settle; nothing in this app's authoring surface creates them.
- Byte arrays cross the engine boundary as real buffers: `JsArrayBuffer::from_byte_block(AlignedVec<u8>, ctx)` and `JsArrayBuffer::to_vec()` (`src/object/builtins/jsarraybuffer.rs:103`, `:285`), `JsUint8Array::from_array_buffer(buffer, ctx)` / `from_iter` (`src/object/builtins/jstypedarray.rs:1020`, `:1074`) — the `tm:fs` bytes API does not go through JSON (`JsValue::to_json` is JSON-typed only).
- `Job::FinalizationRegistryCleanupJob(NativeAsyncJob)` exists (`src/job.rs:757`; variant docs `:730-755`): the job **suspends awaiting an engine signal** — routing it into the async queue and `block_on`-ing it parks the run thread forever, and boa's docs recommend running it separately from other jobs and excluding it from `run_jobs` exit conditions (`SimpleJobExecutor` keeps a dedicated `finalization_registry_jobs` queue, `src/job.rs:873`). The host hook is spec-optional ("Implementations may omit FinalizationRegistry callbacks for any reason", `src/job.rs:746`).
- Module loading itself rides the custom executor: `SourceTextModule` enqueues its load continuation as an async job (`src/module/source.rs:618`), and dynamic `import()` calls the loader through the same machinery (`src/vm/opcode/call/mod.rs:352`) — draining `run_jobs` settles `Module::load` and `import()` expressions alike.
- `ContextBuilder::build()` is fallible (`JsResult<Context>`, `src/context/mod.rs:1195`). `JsValue::to_json` returns `JsResult<Option<Value>>` — `Ok(None)` is `undefined` (`src/value/conversions/serde_json.rs:115`); the op bridge maps it to JSON `null` (§2.3).
- **Strict mode:** modules are strict by spec — and bodies are *already* strict today: the iframe shim IIFE opens with `"use strict"` (`bridge.ts:109-110`) and the body is a direct `eval` inside it, which inherits strictness. The move to modules is therefore not a strictness change; §2.4 makes strictness an explicit, documented contract instead of an accident.

**Existing code this design builds on:**

- Worker-thread pattern for `!Send` engines: `src-tauri/src/bash.rs:106` (`create_bash_sandbox`) — dedicated OS thread, `mpsc` requests, `oneshot` replies, tokio multi-thread runtime inside the thread for `block_on`.
- Sandbox path containment: `bash::resolve_under(root, rel)` (used across `schedule.rs`, e.g. `src-tauri/src/schedule.rs:1154`).
- Widget store semantics (event queue, `once` waiters, removal-settles-null, state snapshots): `src/widgets/store.ts` — ported to Rust, not reinvented.
- Widget prop validation + framework props (`area`/`z`, to be deleted): `src/widgets/registry.tsx:179` (`validateWidgetProps`).
- Run claim / window guard / actions: `schedule.rs:1111` (`v2_start_run`), `:1378` (`finish_run_inner` window guard), `:221` (`execute_actions`), `Action::Agent` → `AGENT_WAKE` hook at `schedule.rs:278`.
- Run-context vars: `schedule.rs:914` (`build_run_context`).
- Habit day accounting (count/minutes, min/max, immediate max-breach, day resolve): `schedule.rs:1572` (`habit_log_inner`), `:730` (`habit_day_resolve`).
- Headless precedent: `agent_wakes.rs:785` (`cold_wake` building `AgentRuntime::new_headless(data_dir)` with no Tauri app/webview).
- Agent provider layer for `tm.agent.decide`: `agent/providers.rs:80` (`ModelHandle`, non-streaming `completion()` at `:114`), `config_for` slot fallback at `:128`.
- Audio playback is webview-side by design (HTML media via the loopback server — `src/lib/runtime/scriptHandle.ts` ManifestPlayer walk; the loopback server exists because Android chokes on `asset://` streaming, `src-tauri/Cargo.toml` axum comment).
- Parse-error line mapping today: `validators.rs:689` (`check_js_syntax`) wraps bodies in `(async () => {\n...\n})` and maps `file_line = body_first_line + L - 2`; the iframe shim reproduces the same one-line offset (`bridge.ts:336`).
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
free.

Mode is orthogonal to kind: `RunMode::Attached(AppHandle)` (webview alive,
even if backgrounded) vs `RunMode::Headless` (no Tauri app at all — the
`agent_wakes` cold path). UI ops degrade deterministically headless
(§8).

---

## 2. Work area A — the JS runtime in Rust (`src-tauri/src/js/`)

### 2.1 New files and responsibilities

| File | Responsibility |
| --- | --- |
| `src-tauri/src/js/mod.rs` | Public surface: `Runtime` (manager in `AppState`), `StartSpec`, `RunHandle`, `RunMode`, `start()`, settle callbacks into the engine. |
| `src-tauri/src/js/worker.rs` | Per-run OS thread: builds the `Context`, evaluates the entry module, owns the message loop, owns all worker-side run state (widget entries, audio state cache, pending-op map). |
| `src-tauri/src/js/executor.rs` | `TmJobExecutor` implementing `JobExecutor` (`src/job.rs:795`): internal `RefCell` queues for `PromiseJob`/`AsyncJob`/`GenericJob` (modeled on `SimpleJobExecutor`, `src/job.rs:873`), a waker closure into the worker loop. Every non-enumerated arm is handled *deliberately*: `TimeoutJob`/`IntervalJob` dropped (no host surface creates them — the trade-off is that an `Atomics.waitAsync` promise with a timeout would silently never settle, which no authoring surface here produces); `Job::FinalizationRegistryCleanupJob` dropped **by explicit match arm, not an accidental `_ =>` catch-all** (the enum is `#[non_exhaustive]`) — the job suspends awaiting an engine signal, so queueing-and-`block_on`-ing it would park the run thread forever (`src/job.rs:757`, docs `:730-755`), and the host hook is spec-optional: `FinalizationRegistry` cleanup callbacks simply never fire (`SimpleJobExecutor` instead keeps them in a separate queue, `src/job.rs:873` — more machinery than this app needs). `run_jobs` drains `PromiseJob`/`AsyncJob`/`GenericJob` to completion; `NativeAsyncJob` futures are polled inline with `futures_lite::future::block_on` (engine-internal futures — module loads and dynamic imports settle this way, §0 — no external IO). |
| `src-tauri/src/js/loader.rs` | `TmModuleLoader`: resolves `tm:*` specifiers to per-run synthetic modules (§3.1) and every other specifier to files under the agent sandbox root; per-run module cache (`RefCell<HashMap<String, Module>>`) so one `(referrer, specifier)` pair yields the same `Module` across imports within a run (spec requirement, `src/module/loader/mod.rs:161`). |
| `src-tauri/src/js/ops.rs` | The op bridge: host fn → `OpRequest { run_id, op_id, kind: OpKind, args: serde_json::Value, bytes: Option<Vec<u8>> }` over an `mpsc` to tokio; completions come back as `WorkerMsg::OpCompleted { op_id, result: Result<OpValue, String> }` where `enum OpValue { Json(serde_json::Value), Bytes(Vec<u8>) }`. The `bytes` field is the side-channel `tm:fs`'s byte APIs use — arbitrary bytes never ride the JSON envelope (`JsValue::to_json` is JSON-typed only). Worker-side conversions live here too: `OpValue::Bytes` → `JsArrayBuffer::from_byte_block` + a `JsUint8Array::from_array_buffer` view; a `writeBytes` argument is read on the worker via `JsArrayBuffer::to_vec` (§0) and shipped in `bytes`. Holds `pending: HashMap<u64, ResolvingFunctions>` on the worker. |
| `src-tauri/src/js/store.rs` | Rust port of `src/widgets/store.ts`: widget records, prop validation via `js/widgets.rs`, done/once promise slabs, bounded event queues, removal-settles-null, script-visible state snapshots. |
| `src-tauri/src/js/widgets.rs` | Widget prop validators ported from `src/widgets/*.tsx` validators + the new `stack`/`progress`/`stat`/`chart` types (§5). No React here — validation only. |
| `src-tauri/src/js/modules/{ui,audio,fs,db,data,agent}.rs` | The `tm:` module surfaces (§3). Each exports a table of `(name, native fn, arity)` used to build the synthetic module and, where useful, shared `Send` run state (`Arc<RunShared>`). |
| `src-tauri/src/js/audio.rs` | Worker-side audio handle state cache (`position/duration/playing` per handle), nominal-position math ported from `src/lib/runtime/scriptTree.ts` (`collectNodeNames`, `nominalOffsetOf`, `segmentDuration`) for headless mark/zone/timeUntil. |

`AppState` gains `pub js: Arc<js::Runtime>` (`src-tauri/src/lib.rs:81`).
`js::Runtime::new_headless(data_dir: PathBuf)` exists for the cold path
(mirrors `AgentRuntime::new_headless`, `agent/runner.rs:376`).

### 2.2 Run lifecycle (worker thread)

`js::Runtime::start(spec)` spawns a named thread `js-<run_id>` and returns a
`RunHandle { run_id, tx: mpsc::Sender<WorkerMsg>, settle: oneshot… }`.
Thread body (all of this is single-threaded per run; the `Context` never
leaves the thread):

1. Build `Context` via `ContextBuilder::new().job_executor(Rc executor).module_loader(Rc loader).build()?` — fallible (`JsResult<Context>`, `src/context/mod.rs:1195`). No `boa_runtime` extensions; the global object is bare ECMAScript — programs talk to the host only through `tm:` imports.
2. Entry module: `Module::parse(Source::from_reader(body.as_bytes(), Some(Path::new(&format!("/{rel_path}")))), None, &mut ctx)`. The path makes boa's error messages and the loader's relative resolution file-accurate.
3. `module.load(&mut ctx)` → its settlement is driven by the executor itself (module loading enqueues async jobs, `src/module/source.rs:618`; §0), so poll its `JsPromise` by draining `executor.run_jobs(&mut ctx)` between message-poll steps; then `module.link(&mut ctx)?`; then `module.evaluate(&mut ctx)?` → `JsPromise` (`src/module/mod.rs:400`, `:537`, `:581`).
4. Loop:
   - drain `try_recv` messages; for each `OpCompleted` resolve the matching pending `JsPromise` (`JsValue::from_json` for `OpValue::Json`; buffer construction for `OpValue::Bytes`, §2.1) and record side results; for `WidgetEvent`/`WidgetState`/`AudioState` update worker-side caches and settle waiter promises; for `Teardown` break;
   - `executor.run_jobs(&mut ctx)` until the queues are empty;
   - check settle conditions: `fail` flag set → failure; entry promise `state()` is `Fulfilled` → success; `Rejected` → failure with the error's message (plus stack, §2.4);
   - if nothing happened, `rx.recv()` (park) — tokio completions and webview invokes arrive as messages, so there is no timer bookkeeping on the worker.
5. On settle/teardown: run `RunOutcome` callback (engine finish/fail for sessions, log-only for programs, nothing for screens), drop the `Context`, exit thread.

`Teardown` mid-`await` simply drops the context (pending promises are GC'd,
the body never resumes) — same end state as today's reject-everything
teardown (`routineRuntime.ts:234`). Known limitation, accepted and
documented for authors: a **synchronous** infinite loop cannot be
interrupted; with per-run threads the damage is one parked thread and the
engine-side give-up still fails the run.

### 2.3 Host functions returning `JsPromise`

Every async host fn follows one pattern (ops live on tokio; the worker only
resolves):

```rust
fn native_wait(_this: JsValue, args: &[JsValue], ctx: &mut Context)
    -> JsResult<JsValue>
{
    let secs = f64::from_js(&args[0], ctx)?;          // arg extraction
    let (promise, resolve_fns) = JsPromise::new_pending(ctx);
    let op_id = shared.next_op_id();                   // Arc<RunShared>
    worker.pending.insert(op_id, resolve_fns);
    shared.op_tx.send(OpRequest { run_id, op_id,
        kind: OpKind::Wait { secs }, args: json!(null), bytes: None });
    Ok(promise.into())
}
```

The tokio side (`js::ops` dispatcher task, plus `spawn_blocking` for
rusqlite/`std::fs`) executes `OpKind` and replies — `OpValue::Json` for
almost everything, `OpValue::Bytes` for `readBytes` (§2.1). Arg
extraction converts outgoing values with `JsValue::to_json`; its
`Ok(None)` (an `undefined` argument, `serde_json.rs:115`) is sent as JSON
`null` — the boundary is defined as undefined≡null, and host fns that
care distinguish absence via `args.len()` before conversion.
**Rust-owned
timing**, debug-time-machine aware: `wait` computes its deadline as
`debug_time::now() + secs` (`debug_time.rs:43` — wall clock + debug
offset) and re-checks it on a sliced sleep loop (each slice sleeps
`min(remaining, 1s)` on `tokio::time::sleep`, then re-reads the shifted
clock), so a debug time-machine skip fast-forwards pending waits the same
way it moves window/lapse logic — a plain `sleep` would read the OS clock
and desynchronize the body from the engine (with §8 auto-start, a skip
would tear down a body that is still legitimately waiting). In release
builds the offset is const-0 (`debug_time.rs:25`) and the loop is just a
sleep. Give-up clears all pending ops by dropping the `RunShared`
completion route (teardown message wins).

`fail(reason)` records the reason into `RunShared` (`first-wins`, exactly
today's `failReason`, `routineRuntime.ts:125`) and returns
`Err(JsError)`; if the body catches it and resolves anyway, the settle
check still reports failure with the recorded reason.

### 2.4 Line offsets (validator ↔ runtime alignment)

With modules, the wrapper dies on **both** sides — bodies are parsed and
evaluated verbatim:

- `validators.rs::check_js_syntax` switches from the `(async () => {…})`
  script wrapper to `parser.parse_module(...)` (boa `Parser` module-goal;
  the `Scope`/`Interner` inputs stay as-is). Mapping becomes
  `file_line = body_first_line + L - 1` (`js_body_first_line`,
  `format.rs:506`). `import`/`export` and top-level `await` become *legal*
  (they were wrapper-rejected before); the destructure line of the old
  wrapper (`const { wait, … } = tm;`) disappears from runtime too.
- Runtime rejections: surface `JsError`'s message; when the error object's
  `stack` string carries `at line L` fragments, remap with the same
  formula before logging/reporting. (Parse-error positions are verified to
  carry `(line, col)` — `validators.rs:726`; runtime stack line numbers are
  remapped only when present, and the doc for authors says errors are
  reported as file-absolute lines whenever boa provides them.)
- **Bodies are strict-mode code — explicitly.** Modules are strict by
  spec, and bodies already run strict today: the iframe shim opens with
  `"use strict"` (`bridge.ts:109-110`) and the body is a direct `eval`
  inside it. So the module switch changes nothing here — but the contract
  moves from accidental to written: FORMAT.md and `tm.d.ts` state that
  bodies are strict (implicit globals throw `ReferenceError` at runtime,
  `with`/octal literals/duplicate parameters are parse errors). No
  validator warning for implicit globals: assignment to an undeclared name
  is *syntactically* fine in strict code — the failure is a runtime
  `ReferenceError` the validator's parse-only check cannot see.

### 2.5 Files deleted by this area

- `src/lib/runtime/bridge.ts` (iframe shim + postMessage RPC)
- `src/lib/runtime/routineRuntime.ts` (iframe lifecycle + parent ops)
- The hidden-iframe creation path, `SANDBOX_SRCDOC`, and the `tm` ambient
  object entirely.

`src/lib/runtime/scriptHandle.ts` is *rewritten*, not deleted: it becomes
the event-driven webview audio manager (§4.4) keeping
prepare/play/pause/seek/loopZone and the nominal-timeline walk
(`ManifestPlayer` stays a webview component).

---

## 3. Work area B — the `tm:` module surface

Importable virtual modules instead of an ambient `tm`. The loader
recognizes exactly the bare specifiers `tm:ui`, `tm:audio`, `tm:fs`,
`tm:db`, `tm:data`, `tm:agent`; anything else resolves as a sandbox file
(§3.2). Each `tm:` module is built per run as a `Module::synthetic` whose
initializer `set_export`s native functions (`src/module/mod.rs:306`,
`src/module/synthetic.rs:201`). `tm.d.ts` (§10) is the authoring contract.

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

### 3.2 File-module resolution (the loader's non-`tm:` path)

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
  rusqlite path (`log_activity`, `schedule.rs:153`; the file lives inside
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

### 3.4 Cargo.toml

```toml
boa_engine = { version = "0.22.0", default-features = false, features = ["annex-b"] }
# Direct dep for `futures_lite::future::block_on` in TmJobExecutor (the same
# approach boa's own SimpleJobExecutor uses internally). Already in the graph
# as a transitive dep (Cargo.lock: futures-lite 2.6.1); declaring it pins it
# for our use instead of relying on boa's internals keeping it.
futures-lite = "2.6"
```

Same 0.22 line as the pinned parser crates. `boa_runtime` /
`boa_wintertc` are **not** added.

---

## 4. Work area C — runtime ↔ webview protocol

### 4.1 Rust → webview (Tauri events; payloads carry `run_id` + per-run `seq`)

| Event | Payload | Meaning |
| --- | --- | --- |
| `tm-run-started` | `{ run_id, kind: "routine"\|"task"\|"program"\|"screen", title, headless }` | a run context came up; renderers may attach |
| `tm-widget-op` | `{ run_id, seq, op: "add"\|"patch"\|"remove", id, record? }` | widget tree ops; `record = { id, type, props, state }` (Rust-validated); `patch` is the merged new props |
| `tm-audio-op` | `{ run_id, seq, op, handle, src?, args? }` | `prepare`, `play`, `pause`, `resume`, `stop`, `setVolume`, `setSpeed`, `seek`, `loopZone` — driven by the webview audio manager |
| `tm-widget-request` | `{ run_id, widget_id, op: "save", name, req_id }` | script-initiated widget round-trip (voice save) |
| `tm-run-settled` | `{ run_id, ok, reason? }` | run finished/failed/abandoned |
| `v2-notify` | `{ title, body }` | `notify()` — reused as-is (NoticeToasts already fronts it) |

Ordering: `seq` is a monotonic per-run counter; renderers apply ops in seq
order and re-sync from `tm_attach_run` after any gap.

### 4.2 Webview → Rust (invoke commands, registered in `lib.rs`)

| Command | Payload | Meaning |
| --- | --- | --- |
| `tm_attach_run` | `run_id` | → `{ seq, records: WidgetRecord[], audio: AudioRow[] }` snapshot for late attach (session open, screen navigation, program overlay) |
| `tm_widget_event` | `{ run_id, widget_id, event, payload }` | widget event → run store (queues/resolves `once`, fans to `on`) |
| `tm_widget_state` | `{ run_id, widget_id, state }` | script-visible state snapshot → worker cache (`w.state`) |
| `tm_widget_done` | `{ run_id, widget_id, value }` | widget completion → resolves `w.done` |
| `tm_audio_event` | `{ run_id, handle, event: "started"\|"ended"\|"error"\|"node"\|"position", position?, name? }` | audio manager reports; Rust caches nominal state and resolves `end`/`mark`/`zone` promises |
| `tm_widget_result` | `{ run_id, req_id, ok: true, path }\|{ ok: false, error }` | answers `tm-widget-request` |
| `tm_give_up` | `run_id` | teardown + engine fail path (replaces the frontend's `failRun` call for teardown-initiated gives-up) |

### 4.3 Stage host (webview)

`src/widgets/stage.tsx` becomes a dumb scroll container: it subscribes to a
`RunRenderer` store (per `run_id`, fed by `tm-widget-op`/`tm_attach_run`)
and renders blocks in order (§5). No `WidgetStore` class in the webview at
all — deleted. Widget components keep receiving `WidgetControl`
(`setState`/`complete`/`emit` become thin invokes of the commands above;
`observeAudio` subscribes to the audio manager's position feed). The
per-widget error boundary stays.

### 4.4 Audio (webview playback, Rust-owned API + timing truth)

- The rewritten `scriptHandle.ts` (audio manager) keeps the manifest
  pipeline (`manifest_status` → `render_manifest` → `read_manifest`,
  import splicing, `ManifestPlayer` walk, nominal positions) and the chrome
  rows. It is driven by `tm-audio-op` events instead of bridge RPCs, and
  reports back via `tm_audio_event` (~5 Hz position, node crossings,
  started/ended).
- Rust holds the handle table: `play` resolves the script's promise when
  the webview reports `started` (or immediately in headless mode); `end`,
  `mark`, `zone` promises settle on Rust's receipt of `ended`/`node`; the
  `position`/`duration`/`playing` getters read the worker-side cache fed by
  `position` events. `timeUntil` computes from the ported nominal math
  (`js/audio.rs`) against the cached position.
- **Headless audio** (no webview): `prepare`/`play` call the Rust render
  path directly (the manifest pipeline is already Rust — the webview merely
  invokes it); `end` resolves after the manifest's nominal duration on a
  tokio timer (the same debug-time-aware sliced deadline helper `wait`
  uses, §2.3); marks/zones resolve when the nominal clock crosses their
  offsets; `pause`/`seek` etc. adjust the nominal clock. Silent by
  definition. `attached` (`tm:ui`) tells bodies which world they are in.

### 4.5 Voice save round-trip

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
`AREA_PRESET_RECTS`, and per-type `layout` defaults all die
(`src/widgets/registry.tsx:36-55`, `:109-112`, `src/widgets/stage.tsx:34-67`).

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
  `Action::Js { src }`, validator reference checks (`js` → existing file).
  `schedule.rs::execute_action`'s `Action::Js` arm enqueues a run via
  `state.js.start(...)` fire-and-forget (like `Action::Agent`'s detach,
  `schedule.rs:278`) and returns `"program started: <src>"`; activity
  feature `program`.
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

`StartSpec` enum (in `js/mod.rs`): `Routine { run_id, ref_id }`, `Task {
iid, template }`, `Program { rel_path }`, `Screen { rel_path }` — all
carrying body + vars + mode; the engine call-backs differ per arm
(sessions call `finish_run_inner`/fail path, programs just log).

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
  resolving. Teardown on navigation (or app close) drops the context;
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
  (`js::Runtime::new_headless(data_dir)`), used from the Android cold path
  (`agent_wakes.rs:785` pattern). Everything engine-side (rusqlite stores,
  bash sandbox-less file ops, render pipeline, providers) already works off
  plain paths — the headless agent runtime proves it.
- Degrade rules (uniform, documented in `tm.d.ts` + `runtime-api.md`):
  - `show` resolves to a **stub handle for an already-gone widget**:
    `w.done` and `w.once(event)` resolve `null` immediately, `w.state` is
    the initial snapshot, `w.set`/`w.on`/`w.remove`/`w.save` are no-ops
    (`save` rejects). This is the widget-store's existing
    removal-settles-null semantics (`store.ts:186`) — a headless run is
    simply one where every widget is born removed. Bodies branch on
    `tm:ui.attached`.
  - `hide`/`notify` (toast part) no-op; `notify` still logs activity.
  - audio goes to the silent nominal clock (§4.4).
  - everything else (`wait`, `log`, `tm:fs`, `tm:db`, `tm:data`,
    `tm.agent.*`) works identically.
- Auto-start policy for **scheduled** routines: when reconcile opens a
  pending scheduled occurrence's window, the engine starts the run in the
  runtime in the current mode (Attached when the app process lives — even
  backgrounded; Headless in the cold path). Foregrounded runs surface via
  `tm-run-started` (the frontend opens the session surface, precedent:
  `v2-autoplay`, `schedule.rs:268`); backgrounded attached runs render
  invisibly (interactive widgets sit until the timeframe lapses them —
  today's occurrence-window semantics, unchanged); cold runs execute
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
  goals) — today's habit-card UX (`v2_habit_log` flow, `schedule.rs:1551`)
  reimplemented on `v2_goal_log`.
- A template with `goal` **and** a body → running the session marks
  progress on completion: count goals +1 per completed run; minutes goals
  + elapsed run minutes (`resolved − started`, clamped 1..=1440). Both
  surfaces just mark progress; the accounting is engine-side.
- `task {template}` actions on a goal template are a validator error (a
  file wears one hat; `tasks/*.js` is the type that wears both).
- Engine: `goal_days (template TEXT, day TEXT, count INTEGER, status
  TEXT, PRIMARY KEY(template, day))` replaces `habit_days` (schema in
  `ensure_schema`, `schedule.rs:87`; no migration — clean slate).
  Accounting ported from `habit_log_inner`/`habit_day_resolve`
  (`schedule.rs:1572`, `:730`): max-type breach (`count > target` at log
  time) fails immediately; min-type success fires the moment the target is
  reached; **lazy day-end evaluation** in reconcile: an open `goal_day`
  from a previous local day resolves success (min: reached; max: not
  exceeded) or failure; minutes accumulate per log (1..=1440 per call).
- Streak protection: an active exemption suppresses the day-end failure →
  status `exempt` (streak-neutral, like `lapsed-exempt` today,
  `schedule.rs:983`). `format::Scope::Habits` dies; the exemption grammar
  takes `routines | tasks | all` (validators suggest `tasks` for `habits`).
- Frontend: `HabitCard`/`HabitDetail`/`v2_habit_log`/`v2_habit_history`
  are replaced by goal-aware `TaskCard` variants; `habits/*.md` parsing
  (`parse_habit`, `format.rs:985`), the `habits/` seed dir, and
  habit validators are deleted. `build_run_context` gains goal-template
  stats (`streak` over `goal_days`).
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
  (`schedule.rs:212`, `register_agent_wake`) — the `agent {message}`
  action's queue, fire-and-forget, one line of code behind the host fn.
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
  validate (label ∈ labels, etc.). **Local fallback** when no model/key or
  any error: deterministic — keyword-overlap scoring of labels/question
  against `context` tokens; ties → first option, `confidence: 0`;
  `yesno` → `yes: false, confidence: 0`; `probability` → `p: 0.5`. The
  fallback result is always marked `source: "local"` so bodies can distrust
  it. Full mid-session `agent.ask` stays out of scope.

---

## 10. Work area K — docs & lockstep surfaces

- **`tm.d.ts` is THE agent-facing API reference** — the typed contract of
  the `tm:` modules. Lives at `src-tauri/internal-docs/tm.d.ts`, seeded to
  `agent_data/docs/internal/tm.d.ts` by `seed_internal_docs` (`bash.rs:621`
  — add the entry; it overwrites on app updates like the other internal
  docs). Sketch (abridged; the shipped file is complete and
  comment-annotated):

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
src-tauri/Cargo.toml` and `npm run build` green. Later phases must not
re-litigate earlier ones.

1. **A — runtime core (headless-first).** Cargo deps (§3.4:
   `boa_engine 0.22` + `futures-lite`); `js/` skeleton
   (mod/worker/executor/loader/ops); `tm:ui`
   (wait/show/hide stub/headless rules/log/notify/fail) + `tm:data`
   (vars/runId). `check_js_syntax` stays script-goal in this phase — the
   validator switch is bound to the runtime switch in B (below). Rust
   unit tests (they parse bodies as modules directly, validator
   untouched): TLA module evaluates; `wait` ordering (incl. a debug-time
   skip fast-forwarding a pending wait); headless `show` returns the stub
   handle; `fail` first-wins; sandbox file imports resolve and are
   per-run; worker-side error-line remap.
2. **B — sessions move onto it (validator + runtime switch together).**
   `tm:ui` full handle surface; `js/store.rs`
   + `js/widgets.rs` (ported validators); event/commands protocol (§4.1–
   4.2); `v2_start_run` starts the run in Rust (body/vars stop crossing to
   the webview); ScriptSessionView + Stage rewrite (§4.3); audio manager
   rewrite (§4.4); voice save round-trip; **in the same phase**,
   `check_js_syntax` switches to module-goal parsing with the §2.4 offset
   change — module syntax (`import`/`export`/TLA) must not validate legal
   a moment before the runtime can execute it (the iframe wrapper wraps
   the body in a function, where `import` declarations are illegal, so a
   module-valid file would die instantly at eval between the two
   switches); **delete** `bridge.ts`, `routineRuntime.ts`, iframe path,
   webview `WidgetStore`.
3. **C — flow layout + widgets.** Flow Stage; `stack` (+child placement
   props); `progress`/`stat`/`chart`; delete `area`/`z` everywhere;
   media/beatmeter adaptation. Rust validators for the new types.
4. **D — programs + `js` action.** Grammar, `run_program`, Today Programs
   section, run pill + generic run view, `Action::Js` (fire-and-forget).
5. **E — `tm:fs` + `tm:db` + full `tm:data`.** File APIs (incl. the bytes
   side-channel round-trip: `writeBytes`/`readBytes` through the op bridge,
   binary-identical; and the §3.3 carve-outs: every mutating op on
   `activity.db`/`docs/internal/**` rejects, `tm:db` readonly-only on
   `activity.db`); rusqlite pool +
   journal pinning (§3.3); `points`/`occurrences`/`chastity`/`today`.
   `goalProgress` lands with G (it needs the `goal_days` schema). `data.md`
   rules.
6. **F — screens.** `parse_screen`, `open_screen`, ScreenView, teardown-on-
   navigation, simultaneous contexts smoke test (screen + session).
7. **G — habits fold into tasks.** `goal` grammar + `goal_days` + day-end
   reconcile + log commands + Today cards merge; delete habits parsing,
   commands, cards, `Scope::Habits`; `tm:data.goalProgress`.
8. **H — chastity chip.** `chastity-changed` event + chip/card (§9.2).
9. **I — agent ops.** `tm:agent.wake` + `decide` (provider slot, JSON
   constraint, local fallback) + tests with a stub provider.
10. **J — headless + auto-start.** `RunMode` plumbing through reconcile;
    routine auto-start policy; generalized alarms + `headless_due_pass`
    (Android); headless audio nominal clock (§4.4) if not already in B/E.
11. **K — docs lockstep.** `tm.d.ts`, FORMAT.md rewrite, internal-docs,
    examples, framework-cli mirror, seeding lists — one phase so the
    surfaces cannot drift apart.

Deletions happen in the phase that obsoletes them (B deletes the iframe;
G deletes habits) — no compat shims anywhere.
