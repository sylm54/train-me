//! The per-run worker thread: builds the boa `Context`, parses and
//! evaluates the entry module, owns the message loop, and owns all
//! worker-side run state ([`WorkerCore`]: widget store, audio cache,
//! pending-op map). One OS thread per run context — the `Context` is
//! `!Send` and never leaves this thread — so N simultaneous contexts
//! (a screen mounting while a session runs) are free.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use boa_engine::builtins::promise::PromiseState;
use boa_engine::job::JobExecutor;
use boa_engine::module::Module;
use boa_engine::object::builtins::{AlignedVec, JsArrayBuffer, JsPromise, JsUint8Array};
use boa_engine::builtins::promise::ResolvingFunctions;
use boa_engine::context::ContextBuilder;
use boa_engine::object::JsObject;

use boa_engine::property::PropertyDescriptor;
use boa_engine::{Context, JsError, JsNativeError, JsResult, JsString, JsValue, NativeFunction, Source};
use serde_json::{Map, Value};

use super::audio::{AudioCache, AudioEntry, Phase, PreparedScript};
use super::executor::TmJobExecutor;
use super::loader::TmModuleLoader;
use super::ops::{AudioEventKind, OpValue, RunKind, RunShared, Snapshot, WorkerMsg};
use super::store::WidgetStore;

// ============================================================================
// Worker-core: everything worker-side
// ============================================================================

/// All worker-side run state behind one `Rc<RefCell<…>>` that host
/// functions and the loader capture.
pub struct WorkerCore {
    pub run: ArcLikeShared,
    pub pending: HashMap<u64, ResolvingFunctions>,
    pub store: WidgetStore,
    pub audio: AudioCache,
    next_audio_id: u64,
    next_db_id: u64,
    /// 1-based file line of the body's first line (error remap).
    pub body_first_line: usize,
    pub body_lines: usize,
}

use std::sync::Arc;

pub type ArcLikeShared = Arc<RunShared>;

impl WorkerCore {
    pub fn next_audio_id(&mut self) -> String {
        self.next_audio_id += 1;
        self.next_audio_id.to_string()
    }

    /// The worker mints `tm:db` handle ids (`db1`, `db2`, …) so the
    /// dispatcher-side pool and the handle object agree without round-
    /// tripping an id through the op result.
    pub fn next_db_id(&mut self) -> String {
        self.next_db_id += 1;
        format!("db{}", self.next_db_id)
    }
}

pub type SharedCore = Rc<RefCell<WorkerCore>>;

/// Build a native function over the worker core.
///
/// # SAFETY
///
/// `NativeFunction::from_closure` requires the closure to hold no
/// GC-traceable captures that could be unrooted. The only engine objects
/// reachable through [`WorkerCore`] (promise resolvers, `on` callbacks)
/// are values *cloned out* of the engine into plain Rust structures —
/// clones are rooted for the GC's purposes and are never written into a
/// traced object from here — so leaving them untraced is sound (worst
/// case they outlive their need by the run's lifetime, which is bounded).
pub(crate) fn native_fn<F>(core: &SharedCore, f: F) -> NativeFunction
where
    F: Fn(&JsValue, &[JsValue], &SharedCore, &mut Context) -> JsResult<JsValue> + 'static,
{
    let core = core.clone();
    unsafe { NativeFunction::from_closure(move |this, args, ctx| f(this, args, &core, ctx)) }
}


// ============================================================================
// Settle
// ============================================================================

/// How the run's body ended.
#[derive(Clone, Debug, PartialEq)]
pub enum SettleOutcome {
    Success,
    Failure(String),
    /// Torn down (navigation / give-up) — nothing recorded engine-side
    /// by the worker; whoever asked for teardown decides.
    Abandoned,
}

/// What the worker reports back when the thread exits.
#[derive(Clone, Debug)]
pub struct SettleInfo {
    pub outcome: SettleOutcome,
    pub lines: Vec<String>,
    pub balance: Option<i64>,
}

// ============================================================================
// The worker
// ============================================================================

pub(super) struct WorkerSpec {
    pub kind: RunKind,
    pub run_id: String,
    pub title: String,
    pub body: String,
    pub entry_path: String,
    pub vars: Map<String, Value>,
    pub body_first_line: usize,
    pub shared: Arc<RunShared>,
    pub rx: std::sync::mpsc::Receiver<WorkerMsg>,
}

/// Thread body. Returns the settle info; the thread owner (mod.rs's
/// spawn closure) publishes it after run-end cleanup so a `join()`ing
/// test never observes pre-cleanup global state.
pub(super) fn run_worker(spec: WorkerSpec) -> Result<SettleInfo, String> {
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run_worker_inner(spec)));
    match result {
        Ok(r) => r,
        Err(panic) => {
            let msg = panic_message(panic);
            Ok(SettleInfo {
                outcome: SettleOutcome::Failure(format!("script runtime panicked: {msg}")),
                lines: Vec::new(),
                balance: None,
            })
        }
    }
}

/// Publish the settle report for `RunHandle::join` (tests) and wake the
/// waiter. Called by the thread owner AFTER the run's cleanup (registry
/// removal, `tm:db` pool reap) so the report's visibility implies the
/// run is fully gone.
pub(super) fn publish_settle(shared: &Arc<RunShared>, info: SettleInfo) {
    let mut guard = shared.settle.lock().unwrap_or_else(|e| e.into_inner());
    *guard = Some(info);
    std::sync::Condvar::notify_all(&shared.settle_cv);
}

/// The settle a worker that could not report its own end owes its view.
/// Every exit the body drives reports itself through `emit_settled`
/// (success, failure, teardown); the two that cannot are an engine-level
/// error (`run_worker_inner`'s `?` returns) and a panic — either would
/// leave a mounted Stage empty for good, with nothing to say. Reports
/// `false` when a settle already went out (or the run was superseded, so
/// the id belongs to its replacement).
pub(super) fn settle_unreported(shared: &RunShared, run_id: &str, reason: &str) -> bool {
    use std::sync::atomic::Ordering;
    if shared.superseded.load(Ordering::Relaxed) {
        return false;
    }
    if shared.settled_emitted.swap(true, Ordering::Relaxed) {
        return false;
    }
    shared.emit(
        "tm-run-settled",
        serde_json::json!({
            "run_id": run_id,
            "ok": false,
            "reason": reason,
            "lines": [],
            "balance": null,
        }),
    );
    true
}

fn panic_message(panic: Box<dyn std::any::Any + Send>) -> String {
    if let Some(s) = panic.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = panic.downcast_ref::<String>() {
        s.clone()
    } else {
        "unknown panic".to_string()
    }
}

fn run_worker_inner(spec: WorkerSpec) -> Result<SettleInfo, String> {
    let body_lines = spec.body.lines().count().max(1);
    let core = Rc::new(RefCell::new(WorkerCore {
        run: spec.shared.clone(),
        pending: HashMap::new(),
        store: WidgetStore::default(),
        audio: AudioCache::default(),
        next_audio_id: 0,
        next_db_id: 0,
        body_first_line: spec.body_first_line,
        body_lines,
    }));

    let executor = Rc::new(TmJobExecutor::new());
    let loader = Rc::new(TmModuleLoader::new(
        spec.shared.agent_dir.clone(),
        core.clone(),
        spec.vars.clone(),
        spec.run_id.clone(),
        // `tm:setup` exists for onboarding runs only — presence of the
        // setup backing is what makes the specifier resolvable.
        spec.shared.setup.is_some(),
    ));

    let mut ctx = ContextBuilder::new()
        .job_executor(executor.clone())
        .module_loader(loader.clone())
        .build()
        .map_err(|e| format!("engine init failed: {e}"))?;

    // Close the `Atomics.waitAsync` hazard at the source: both are
    // unconditionally registered builtins in a default boa context, and
    // `Atomics.waitAsync` with a timeout on a SharedArrayBuffer is the
    // one engine-internal path that enqueues a `TimeoutJob` — which
    // `TmJobExecutor` drops by explicit arm, leaving a promise that
    // silently never settles. Overwriting the two globals with
    // `undefined` (they are spec-configurable, so redefinition is legal)
    // turns that into a loud TypeError at the call site. The executor's
    // drop arm stays as defense-in-depth for any future engine-internal
    // source; a failure here must not kill an otherwise-fine run, so the
    // result is ignored.
    for name in ["SharedArrayBuffer", "Atomics"] {
        let _ = ctx.register_global_property(
            JsString::from(name),
            JsValue::undefined(),
            boa_engine::property::Attribute::WRITABLE | boa_engine::property::Attribute::CONFIGURABLE,
        );
    }

    // A run context came up; renderers may attach (attached runs only).
    spec.shared.emit(
        "tm-run-started",
        serde_json::json!({
            "run_id": spec.run_id,
            "kind": spec.kind.as_str(),
            "title": spec.title,
            "headless": !spec.shared.is_attached(),
        }),
    );

    // ── Entry module: TS strip, then parse, load, link, evaluate ───────
    // A `.ts` body goes through one tsr pass first (check + emit-strip,
    // `js/ts.rs`): diagnostics with Error severity fail the run with their
    // rendered text; a clean body is REPLACED by its type-stripped emit —
    // type annotations deleted, `import`/`export` verbatim — and boa
    // parses and evaluates exactly that. The emit's source map rides
    // along so the remapper below reports the author's lines.
    let mut ts_map: Option<super::ts::SourceMap> = None;
    let entry_source: String = if super::ts::is_ts_path(&spec.entry_path) {
        let check =
            super::ts::check_and_emit(&spec.body, &spec.entry_path, &spec.shared.agent_dir);
        match check.emitted {
            Some(emitted) => {
                ts_map = emitted.map;
                emitted.js
            }
            None => {
                let msg = super::ts::render_failures(&check);
                return Ok(settle(&spec, SettleOutcome::Failure(msg)));
            }
        }
    } else {
        spec.body.clone()
    };
    let remapper = LineRemapper {
        first_line: spec.body_first_line,
        last_line: spec.body_first_line + body_lines.saturating_sub(1),
        map: ts_map.as_ref(),
    };

    let path = std::path::PathBuf::from(&spec.entry_path);
    let module = match Module::parse(
        Source::from_reader(entry_source.as_bytes(), Some(&path)),
        None,
        &mut ctx,
    ) {
        Ok(m) => m,
        Err(e) => {
            let msg = remapper.remap(&e.to_string());
            return Ok(settle(&spec, SettleOutcome::Failure(msg)));
        }
    };

    let load = module.load(&mut ctx);
    // Module loading rides the executor (async jobs); drain until the
    // load promise settles.
    loop {
        Rc::clone(&executor).run_jobs(&mut ctx).map_err(|e| e.to_string())?;
        match load.state() {
            PromiseState::Pending => {
                if Rc::clone(&executor).is_empty() {
                    // Nothing can progress the load without new jobs — a
                    // loader error would have rejected; a stuck Pending
                    // here means an unsatisfiable import graph.
                    let msg = "module loading stalled (unsatisfied import?)".to_string();
                    return Ok(settle(&spec, SettleOutcome::Failure(msg)));
                }
            }
            PromiseState::Fulfilled(_) => break,
            PromiseState::Rejected(reason) => {
                let msg = remapper.remap(&format!("{}", display_value(&reason, &mut ctx)));
                return Ok(settle(&spec, SettleOutcome::Failure(msg)));
            }
        }
    }
    if let Err(e) = module.link(&mut ctx) {
        let msg = remapper.remap(&e.to_string());
        return Ok(settle(&spec, SettleOutcome::Failure(msg)));
    }
    let entry = match module.evaluate(&mut ctx) {
        Ok(p) => p,
        Err(e) => {
            let msg = remapper.remap(&e.to_string());
            return Ok(settle(&spec, SettleOutcome::Failure(msg)));
        }
    };

    // ── The loop ───────────────────────────────────────────────────────
    let mut torn = false;
    let outcome = loop {
        // 1. Drain every waiting message (each may run engine code).
        let mut progressed = false;
        while let Ok(msg) = spec.rx.try_recv() {
            progressed = true;
            if matches!(msg, WorkerMsg::Teardown) {
                torn = true;
                break;
            }
            handle_message(&mut ctx, &core, msg);
        }
        if torn {
            break SettleOutcome::Abandoned;
        }

        // 2. Drain the job queues.
        Rc::clone(&executor).run_jobs(&mut ctx).map_err(|e| e.to_string())?;

        // 3. Settle conditions.
        if let Some(reason) = spec.shared.fail_reason() {
            break SettleOutcome::Failure(reason);
        }
        match entry.state() {
            PromiseState::Fulfilled(_) => break SettleOutcome::Success,
            PromiseState::Rejected(reason) => {
                let msg = remapper.remap(&format!("{}", display_value(&reason, &mut ctx)));
                break SettleOutcome::Failure(msg);
            }
            PromiseState::Pending => {}
        }

        // 4. Nothing happened — park until a message arrives (tokio
        //    completions and webview invokes are the only wake sources).
        if !progressed && executor.is_empty() {
            match spec.rx.recv() {
                Ok(msg) => {
                    if matches!(msg, WorkerMsg::Teardown) {
                        torn = true;
                        break SettleOutcome::Abandoned;
                    }
                    handle_message(&mut ctx, &core, msg);
                }
                Err(_) => {
                    // Every sender dropped (runtime teardown) — abandon.
                    break SettleOutcome::Abandoned;
                }
            }
        }
    };

    // Teardown mid-`await` drops the context right after this — pending
    // promises are GC'd and the body never resumes (same end state as
    // the old runtime's reject-everything teardown).
    if torn {
        spec.shared.torn_down.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    Ok(settle(&spec, outcome))
}

/// Run the engine settle callback + emit `tm-run-settled`, then return
/// the info. The context (with every pending promise) drops right after
/// the caller returns — teardown-equivalent for anything still awaiting.
fn settle(spec: &WorkerSpec, outcome: SettleOutcome) -> SettleInfo {
    let info = engine_settle(spec, outcome);
    emit_settled(spec, &info);
    info
}

/// The engine settle callback, per run kind: sessions call the engine
/// finish/fail path (window-guarded, actions fire, activity logged);
/// programs have no occurrence and no actions — the settle is log-only
/// (`program` / `done` | `fail`); screens record nothing at all (§7) —
/// no occurrence, no activity line, no actions. A failed screen body
/// still reports its reason to the mounted view via `tm-run-settled`
/// (`emit_settled`), which is the only surface that sees it.
fn engine_settle(spec: &WorkerSpec, outcome: SettleOutcome) -> SettleInfo {
    use crate::schedule;
    let app = match &spec.shared.mode {
        super::ops::RunMode::Attached(app) => Some(app.clone()),
        super::ops::RunMode::Headless => None,
    };
    match &spec.kind {
        RunKind::Program => {
            let no_record = SettleInfo { outcome: outcome.clone(), lines: Vec::new(), balance: None };
            match &outcome {
                SettleOutcome::Success => {
                    schedule::log_activity(&spec.shared.agent_dir, "program", "done", &spec.title);
                    no_record
                }
                SettleOutcome::Failure(reason) => {
                    schedule::log_activity(&spec.shared.agent_dir, "program", "fail", reason);
                    no_record
                }
                // Navigation/give-up records nothing (the teardown owner
                // decides — same contract as sessions).
                SettleOutcome::Abandoned => no_record,
            }
        }
        // Screens record NOTHING for any outcome — not even an activity
        // line. Screens mount/unmount on navigation, potentially many
        // times a day; nothing they do engine-side is ever recorded
        // unless the body itself logs (its own `log()` calls).
        RunKind::Screen => SettleInfo { outcome, lines: Vec::new(), balance: None },
        // The onboarding script has no occurrence and no actions either —
        // only an activity line says how the setup went (its own `load`s
        // and `log()` calls land beside it).
        RunKind::Onboarding => {
            let no_record = SettleInfo { outcome: outcome.clone(), lines: Vec::new(), balance: None };
            match &outcome {
                SettleOutcome::Success => {
                    schedule::log_activity(&spec.shared.agent_dir, "onboarding", "done", &spec.title);
                    no_record
                }
                SettleOutcome::Failure(reason) => {
                    schedule::log_activity(&spec.shared.agent_dir, "onboarding", "fail", reason);
                    no_record
                }
                // Abandoned (the user backed out of the wizard): nothing.
                SettleOutcome::Abandoned => no_record,
            }
        }
        RunKind::Routine | RunKind::Task => match &outcome {
            SettleOutcome::Success => match schedule::finish_run_inner(
                &spec.shared.agent_dir,
                &spec.shared.state_dir,
                app.as_ref(),
                &spec.run_id,
            ) {
                Ok(o) => SettleInfo { outcome, lines: o.lines, balance: Some(o.balance) },
                Err(e) => SettleInfo {
                    outcome: SettleOutcome::Failure(format!("engine finish failed: {e}")),
                    lines: Vec::new(),
                    balance: None,
                },
            },
            SettleOutcome::Failure(reason) => {
                schedule::log_activity(&spec.shared.agent_dir, "session", "fail", reason);
                match schedule::fail_run_inner(
                    &spec.shared.agent_dir,
                    &spec.shared.state_dir,
                    app.as_ref(),
                    &spec.run_id,
                ) {
                    Ok(o) => SettleInfo {
                        outcome,
                        lines: o.lines,
                        balance: Some(o.balance),
                    },
                    Err(e) => SettleInfo {
                        outcome: SettleOutcome::Failure(format!("engine fail path errored: {e}")),
                        lines: Vec::new(),
                        balance: None,
                    },
                }
            }
            SettleOutcome::Abandoned => SettleInfo { outcome, lines: Vec::new(), balance: None },
        },
    }
}

/// `tm-run-settled`: `{ run_id, ok, reason?, lines, balance }` — the
/// lines/balance ride along so the session view can render the outcome
/// screen without a second invoke (a documented superset of the design's
/// `{ run_id, ok, reason? }` payload).
fn emit_settled(spec: &WorkerSpec, info: &SettleInfo) -> bool {
    if spec.shared.superseded.load(std::sync::atomic::Ordering::Relaxed) {
        // A newer run replaced this one under the same id (resume racing
        // this teardown): the id belongs to the replacement now, and a
        // stale "torn down" here would settle its freshly-mounted view.
        return false;
    }
    if spec
        .shared
        .settled_emitted
        .swap(true, std::sync::atomic::Ordering::Relaxed)
    {
        return false; // give-up (or an earlier settle) already reported
    }
    let mut payload = Map::new();
    payload.insert("run_id".into(), Value::String(spec.run_id.clone()));
    match &info.outcome {
        SettleOutcome::Success => {
            payload.insert("ok".into(), Value::Bool(true));
        }
        SettleOutcome::Failure(reason) => {
            payload.insert("ok".into(), Value::Bool(false));
            payload.insert("reason".into(), Value::String(reason.clone()));
        }
        SettleOutcome::Abandoned => {
            payload.insert("ok".into(), Value::Bool(false));
            payload.insert("reason".into(), Value::String("torn down".into()));
        }
    }
    payload.insert(
        "lines".into(),
        Value::Array(info.lines.iter().map(|l| Value::String(l.clone())).collect()),
    );
    payload.insert(
        "balance".into(),
        match info.balance {
            Some(b) => serde_json::json!(b),
            None => Value::Null,
        },
    );
    spec.shared.emit("tm-run-settled", Value::Object(payload));
    true
}

// ============================================================================
// Message handling
// ============================================================================

fn handle_message(ctx: &mut Context, core: &SharedCore, msg: WorkerMsg) {
    match msg {
        WorkerMsg::OpCompleted { op_id, result } => {
            let resolvers = core.borrow_mut().pending.remove(&op_id);
            let Some(resolvers) = resolvers else { return };
            match result {
                Ok(value) => {
                    let js = op_value_to_js(ctx, value);
                    let _ = resolvers.resolve.call(&JsValue::undefined(), &[js], ctx);
                }
                Err(e) => reject_with(ctx, &resolvers, &e),
            }
        }
        WorkerMsg::AudioStarted { op_id, handle, tree } => {
            audio_started(ctx, core, op_id, handle, tree);
        }
        WorkerMsg::AudioEvent { handle, event, position } => {
            audio_event(ctx, core, &handle, event, position);
        }
        WorkerMsg::WidgetEvent { widget_id, event, payload } => {
            let callbacks = core
                .borrow_mut()
                .store
                .enqueue_event(&widget_id, &event, payload.clone(), ctx);
            // Fire `on` subscribers (payload as argument).
            let js_payload = JsValue::from_json(&payload, ctx).unwrap_or(JsValue::null());
            for cb in callbacks {
                let _ = cb.call(&JsValue::undefined(), &[js_payload.clone()], ctx);
            }
        }
        WorkerMsg::WidgetState { widget_id, state } => {
            core.borrow_mut().store.update_state(&widget_id, state);
        }
        WorkerMsg::WidgetDone { widget_id, value } => {
            core.borrow_mut().store.complete(&widget_id, value, ctx);
        }
        WorkerMsg::WidgetSaveResult { req_id, result } => {
            let resolvers = core.borrow_mut().pending.remove(&req_id);
            let Some(resolvers) = resolvers else { return };
            match result {
                Ok(path) => {
                    let js = js_str(path);
                    let _ = resolvers.resolve.call(&JsValue::undefined(), &[js], ctx);
                }
                Err(e) => reject_with(ctx, &resolvers, &e),
            }
        }
        WorkerMsg::DbOpened { op_id, handle } => {
            let resolvers = core.borrow_mut().pending.remove(&op_id);
            let Some(resolvers) = resolvers else { return };
            let obj = super::modules::db::build_database(ctx, core, &handle);
            let _ = resolvers
                .resolve
                .call(&JsValue::undefined(), &[JsValue::from(obj)], ctx);
        }
        WorkerMsg::AudioCtl { handle, ctl, name, value, position, span, n } => {
            // Chrome-strip controls arrive without the worker-side math
            // (no tree on the caller) — compute it here.
            let (position, span, n) = if position.is_none() {
                super::modules::audio::ctl_math(core, &handle, &ctl, name.as_deref(), n)
            } else {
                (position, span, n)
            };
            let is_stop = ctl == super::ops::AudioCtl::Stop;
            super::modules::audio::apply_audio_ctl_ctxless(
                core, &handle, &ctl, value, position, span, n, name,
            );
            if is_stop {
                // Stop settles everything worker-side too (the script
                // method does the same before its op).
                settle_audio_end(core, &handle, ctx, None);
            }
        }
        WorkerMsg::GetSnapshot { reply } => {
            let (seq, records, audio) = {
                let core = core.borrow();
                (
                    spec_seq(&core),
                    core.store.records().iter().map(|r| r.to_json()).collect(),
                    core.audio.rows(),
                )
            };
            let _ = reply.send(Snapshot { seq, records, audio });
        }
        WorkerMsg::Teardown => unreachable!("handled by the loop"),
    }
}

fn spec_seq(core: &WorkerCore) -> u64 {
    // The next seq the run would emit — attach snapshots replay in order
    // against it.
    core.run.next_seq()
}

fn reject_with(ctx: &mut Context, resolvers: &ResolvingFunctions, message: &str) {
    let err: JsError = JsNativeError::error().with_message(message.to_string()).into();
    if let Ok(opaque) = err.into_opaque(ctx) {
        let _ = resolvers.reject.call(&JsValue::undefined(), &[opaque], ctx);
    }
}

fn op_value_to_js(ctx: &mut Context, value: OpValue) -> JsValue {
    match value {
        OpValue::Json(v) => JsValue::from_json(&v, ctx).unwrap_or(JsValue::null()),
        OpValue::Bytes(bytes) => bytes_to_uint8array(ctx, bytes),
        // The JSON half builds the object; the byte block lands on it as
        // the `bytes` property (never stringified through JSON).
        OpValue::JsonWithBytes(v, bytes) => {
            let js = JsValue::from_json(&v, ctx).unwrap_or(JsValue::null());
            if let Some(obj) = js.as_object() {
                let _ = obj.set(JsString::from("bytes"), bytes_to_uint8array(ctx, bytes), false, ctx);
            }
            js
        }
    }
}

/// `OpValue::Bytes` → a real `Uint8Array` over a fresh buffer (bytes
/// never ride the JSON envelope).
fn bytes_to_uint8array(ctx: &mut Context, bytes: Vec<u8>) -> JsValue {
    let mut aligned = AlignedVec::<u8>::new(64);
    aligned.extend_from_slice(&bytes);
    JsArrayBuffer::from_byte_block(aligned, ctx)
        .and_then(|buf| JsUint8Array::from_array_buffer(buf, ctx))
        .map(JsValue::from)
        .unwrap_or(JsValue::null())
}

// ── Audio message helpers ───────────────────────────────────────────────────

/// `audio.play` reached audibility: register the entry (with its eagerly
/// created `end` promise) and resolve the pending play op with the
/// handle object.
fn audio_started(ctx: &mut Context, core: &SharedCore, op_id: u64, handle: String, tree: PreparedScript) {
    let resolvers = core.borrow_mut().pending.remove(&op_id);
    let Some(resolvers) = resolvers else { return };

    let (end_promise, end_resolvers) = JsPromise::new_pending(ctx);
    let mut entry = AudioEntry::new(handle.clone(), tree);
    entry.end = Some(end_resolvers);
    let handle_id = entry.id.clone();
    core.borrow_mut().audio.insert(entry);

    let handle_obj = super::modules::audio::build_audio_handle(ctx, core, &handle_id, end_promise);
    let _ = resolvers
        .resolve
        .call(&JsValue::undefined(), &[JsValue::from(handle_obj)], ctx);
}

fn audio_event(ctx: &mut Context, core: &SharedCore, handle: &str, event: AudioEventKind, position: Option<f64>) {
    enum FollowUp {
        None,
        Ended,
        Error(String),
    }
    let follow_up = {
        let mut borrowed = core.borrow_mut();
        let Some(entry) = borrowed.audio.get_mut(handle) else { return };
        if let Some(p) = position {
            entry.position = p;
        }
        match event {
            AudioEventKind::Started | AudioEventKind::Position => FollowUp::None,
            AudioEventKind::Node(name) => {
                entry.passed.insert(name.clone());
                let waiters = entry.waiters.remove(&name);
                match waiters {
                    Some(ws) if !ws.is_empty() => {
                        drop(borrowed);
                        for w in ws {
                            let _ = w
                                .resolve
                                .call(&JsValue::undefined(), &[JsValue::null()], ctx);
                        }
                        FollowUp::None
                    }
                    _ => FollowUp::None,
                }
            }
            AudioEventKind::Ended => FollowUp::Ended,
            AudioEventKind::Error(e) => FollowUp::Error(e),
        }
    };
    match follow_up {
        FollowUp::None => {}
        FollowUp::Ended => settle_audio_end(core, handle, ctx, None),
        FollowUp::Error(e) => settle_audio_end(core, handle, ctx, Some(e)),
    }
}

/// Terminal for a handle: settle `end` (null on natural end/stop, the
/// error message on failure) and resolve remaining mark/zone waiters
/// with null.
pub(crate) fn settle_audio_end(core: &SharedCore, handle: &str, ctx: &mut Context, error: Option<String>) {
    let mut borrowed = core.borrow_mut();
    let core = &mut *borrowed;
    let Some(entry) = core.audio.get_mut(handle) else { return };
    entry.phase = Phase::Ended;
    let end = entry.end.take();
    if !entry.end_settled {
        entry.end_settled = true;
        if let Some(resolvers) = end {
            match error {
                None => {
                    let _ = resolvers.resolve.call(&JsValue::undefined(), &[JsValue::null()], ctx);
                }
                Some(msg) => {
                    let err: JsError = JsNativeError::error().with_message(msg).into();
                    if let Ok(opaque) = err.into_opaque(ctx) {
                        let _ = resolvers.reject.call(&JsValue::undefined(), &[opaque], ctx);
                    }
                }
            }
        }
    }
    let waiters: Vec<ResolvingFunctions> =
        entry.waiters.drain().flat_map(|(_, ws)| ws).collect();
    for w in waiters {
        let _ = w.resolve.call(&JsValue::undefined(), &[JsValue::null()], ctx);
    }
}

// ============================================================================
// Error line remap (validator ↔ runtime alignment)
// ============================================================================

/// Remaps one run's engine rejections to file-absolute lines. For `.js`
/// bodies the emit is verbatim, so the module-relative formula
/// (`file_line = body_first_line + L - 1`, clamped into the body) applies
/// directly. For `.ts` bodies boa saw the type-stripped EMIT, whose lines
/// have shifted — the remapper first walks the emit's source map
/// (`js/ts.rs`) from the reported (line, column) back to the author's
/// line, and only falls back to the formula when the map has no answer.
pub(crate) struct LineRemapper<'a> {
    first_line: usize,
    last_line: usize,
    map: Option<&'a super::ts::SourceMap>,
}

impl LineRemapper<'_> {
    pub(crate) fn remap(&self, msg: &str) -> String {
        let (first_line, last_line) = (self.first_line, self.last_line);
        let re = regex_re();
        re.replace_all(msg, |caps: &regex::Captures| -> String {
            let line: u64 = caps[1].parse().unwrap_or(0);
            if line == 0 {
                return caps[0].to_string();
            }
            let col: Option<u64> = caps
                .get(2)
                .and_then(|c| c.as_str().parse().ok())
                .filter(|&c| c > 0);
            // Map path: emitted (line, column) → author (line, column).
            if let Some(map) = self.map {
                let gen_col = col.map_or(0, |c| (c - 1) as usize);
                if let Some((orig_line, orig_col)) =
                    map.original_position(line as usize, gen_col)
                {
                    let file_line = (self.first_line + orig_line - 1)
                        .clamp(self.first_line, self.last_line.max(self.first_line));
                    return match col {
                        Some(_) => format!("line {file_line}, col {orig_col}"),
                        None => format!("line {file_line}"),
                    };
                }
            }
            let file_line = (first_line + line as usize - 1)
                .clamp(first_line, last_line.max(first_line));
            format!("line {file_line}")
        })
        .into_owned()
    }
}

/// Remap boa's module-relative `line L` fragments to file-absolute lines
/// (`file_line = body_first_line + L - 1`, clamped into the body) — the
/// same formula the module-goal validator uses, so runtime rejections
/// land on the lines the author's editor shows. The map-aware variant is
/// [`LineRemapper`]; this plain form stays for verbatim `.js` bodies.
#[cfg(test)]
pub(crate) fn remap_error_lines(msg: &str, body_first_line: usize, body_lines: usize) -> String {
    let last = body_first_line + body_lines.saturating_sub(1);
    let re = regex_re();
    re.replace_all(msg, |caps: &regex::Captures| -> String {
        let line: u64 = caps[1].parse().unwrap_or(0);
        if line == 0 {
            return caps[0].to_string();
        }
        let file_line = (body_first_line + line as usize - 1).clamp(body_first_line, last.max(body_first_line));
        match caps.get(2) {
            // The regex consumes the column too — carry it through.
            Some(col) => format!("line {file_line}, col {}", col.as_str()),
            None => format!("line {file_line}"),
        }
    })
    .into_owned()
}

fn regex_re() -> &'static regex::Regex {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| regex::Regex::new(r"line (\d+)(?:, col(?:umn)? (\d+))?").expect("valid regex"))
}

// ============================================================================
// Small engine helpers shared with the modules
// ============================================================================

/// Convert a JS props value to JSON, swapping live audio-handle objects
/// for plain `{ "__audioRef": id }` markers (one level deep — handles
/// only ever appear as prop values; a promise-carrying object can never
/// cross the JSON boundary).
/// A rejected promise's reason as a display string (message for
/// errors, best-effort display for anything else).
pub(crate) fn display_value(value: &JsValue, ctx: &mut Context) -> String {
    if let Some(obj) = value.as_object() {
        if let Ok(msg) = obj.get(JsString::from("message"), ctx) {
            if let Some(s) = msg.as_string() {
                return s.to_std_string_escaped();
            }
        }
    }
    if let Some(s) = value.as_string() {
        return s.to_std_string_escaped();
    }
    format!("{value:?}")
}

/// A string value (`JsValue: From<JsString>` only).
pub(crate) fn js_str(s: impl Into<String>) -> JsValue {
    JsValue::from(JsString::from(s.into()))
}

pub(crate) fn props_to_json(v: &JsValue, ctx: &mut Context) -> JsResult<Value> {
    if let Some(obj) = v.as_object() {
        if let Some(id) = audio_marker_of(&obj, ctx)? {
            return Ok(serde_json::json!({ "__audioRef": id }));
        }
        // Undefined ≡ null at the boundary; plain objects pass through
        // `to_json`.
        return match v.to_json(ctx) {
            Ok(Some(json)) => Ok(json),
            _ => Ok(Value::Null),
        };
    }
    match v.to_json(ctx) {
        Ok(Some(json)) => Ok(json),
        _ => Ok(Value::Null),
    }
}

/// An object is an audio handle when it carries the `__audio` marker
/// string (set on every handle the runtime builds).
pub(crate) fn audio_marker_of(obj: &JsObject, ctx: &mut Context) -> JsResult<Option<String>> {
    let marker = obj.get(JsString::from("__audio"), ctx)?;
    if let Some(s) = marker.as_string() {
        Ok(Some(s.to_std_string_escaped()))
    } else {
        Ok(None)
    }
}

/// Define an accessor property (`w.state`-style sync getters).
pub(crate) fn define_getter(
    obj: &JsObject,
    name: &str,
    getter: NativeFunction,
    ctx: &mut Context,
) -> JsResult<()> {
    let f = getter.to_js_function(ctx.realm());
    obj.define_property_or_throw(
        JsString::from(name),
        PropertyDescriptor::builder().get(f).build(),
        ctx,
    )?;
    Ok(())
}
