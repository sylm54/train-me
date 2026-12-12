//! The script runtime (`src-tauri/src/js/`) — feature bodies run as ES
//! modules inside boa, one dedicated OS thread per run context.
//!
//! Public surface: [`Runtime`] (held by `AppState`), [`StartSpec`],
//! [`RunHandle`], [`RunMode`], and the `tm_*` Tauri commands. The
//! worker/executor/loader/ops/store/widgets/audio modules are the
//! internals; see each module's docs and `.dev/design.md` §2–§4.
//!
//! Event protocol (Rust → webview; payloads carry `run_id` + per-run
//! `seq`): `tm-run-started`, `tm-widget-op`, `tm-audio-op`,
//! `tm-widget-request`, `tm-run-settled`, `v2-notify`. Webview → Rust:
//! the `tm_*` invoke commands at the bottom of this file. One addition
//! beyond the design's §4.1/§4.2 tables, documented here: `tm-run-settled`
//! carries `lines`/`balance` so the session view renders its outcome
//! screen without a second invoke, `tm-audio-op` has a `prepareDone`
//! kind (clears the chrome row), and there are two extra commands —
//! `tm_teardown_run` (teardown without an engine fail — navigation) and
//! `tm_audio_control` (the chrome strip's pause/resume/stop route
//! through Rust so `end` settles).
//!
//! Whatever way a worker ends, its run settles exactly once on the wire:
//! one that dies without reporting (engine error, panic) is reported by
//! the thread owner (`worker::settle_unreported`) — a mounted view is
//! never left waiting on a run that already left.
//!
//! Run kinds: routine and task sessions, programs (`js/*`), screens
//! (`screens/*`), and the framework's ONBOARDING script (`onboarding.js`
//! at the sandbox root — started by `crate::setup` after the base install,
//! always attached, the only kind that may import `tm:setup`).

pub mod audio;
pub mod builtin;
pub mod executor;
pub mod loader;
pub mod modules;
pub mod ops;
pub mod store;
pub mod ts;
pub mod widgets;
mod worker;
#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::sync::Arc;

use parking_lot::Mutex;
use serde_json::Value;
use tauri::State;

use ops::{
    AudioCtl, AudioEventKind, OpRequest, RuntimeEnv, RunKind, RunMode, RunShared, Snapshot,
    WorkerMsg,
};
pub use ops::{
    AudioCtl as TmAudioCtl, LoadedPart as TmLoadedPart, RunMode as TmRunMode,
    SetupEnv as TmSetupEnv,
};
pub use worker::{SettleInfo, SettleOutcome};

/// Everything a run context needs to start.
pub struct StartSpec {
    pub kind: RunKind,
    pub run_id: String,
    pub title: String,
    /// The raw JS body (verbatim after the front-matter closer).
    pub body: String,
    /// Virtual sandbox-rooted path for the entry module
    /// (`"/routines/drill.js"`) — makes boa's error messages and the
    /// loader's relative resolution file-accurate.
    pub entry_path: String,
    /// Engine-computed run-context snapshot (`tm:data.vars`).
    pub vars: serde_json::Map<String, Value>,
    pub mode: RunMode,
    /// 1-based file line of the body's first line (error remap).
    pub body_first_line: usize,
    /// The `tm:setup` backing — `Some` for the framework's onboarding
    /// script ONLY (`RunKind::Onboarding`); every other starter passes
    /// `None`, which makes `tm:setup` unimportable in that run.
    pub setup: Option<Arc<ops::SetupEnv>>,
}

/// A live run as the registry holds it.
struct LiveRun {
    worker_tx: std::sync::mpsc::Sender<WorkerMsg>,
    shared: Arc<RunShared>,
}

/// One in-flight `audio.play` awaiting the webview's `started` report.
pub struct PendingStart {
    pub op_id: u64,
    pub tree: audio::PreparedScript,
}

struct RuntimeInner {
    env: RuntimeEnv,
    runs: Mutex<HashMap<String, LiveRun>>,
    op_tx: tokio::sync::mpsc::UnboundedSender<OpRequest>,
    /// Monotonic generation token, stamped onto every `RunShared` so a
    /// run replaced under the same `run_id` (resume racing a
    /// mid-teardown worker) can be told apart everywhere its id is a
    /// registry key (`tm:db` pools, pending starts).
    next_gen: std::sync::atomic::AtomicU64,
}

/// `run_id → handle → (op, tree)` — attached plays resolve when the
/// webview reports `started`. One js `Runtime` lives per process, so a
/// process-global is the natural home (the dispatcher and the commands
/// both reach it without threading the handle everywhere).
static PENDING_STARTS: std::sync::OnceLock<
    Mutex<HashMap<String, HashMap<String, PendingStart>>>,
> = std::sync::OnceLock::new();

fn pending_starts() -> &'static Mutex<HashMap<String, HashMap<String, PendingStart>>> {
    PENDING_STARTS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// The script-runtime manager. One instance lives in `AppState`
/// (`state.js`); `new_headless` builds one for paths with no Tauri app
/// (the Android cold path, tests).
pub struct Runtime {
    inner: Arc<RuntimeInner>,
}

impl Runtime {
    pub fn new(env: RuntimeEnv) -> Self {
        let (op_tx, op_rx) = tokio::sync::mpsc::unbounded_channel::<OpRequest>();
        ops::spawn_dispatcher(env.clone(), op_rx);
        Self {
            inner: Arc::new(RuntimeInner {
                env,
                runs: Mutex::new(HashMap::new()),
                op_tx,
                next_gen: std::sync::atomic::AtomicU64::new(1),
            }),
        }
    }

    /// The headless constructor (no `AppHandle`): mirrors
    /// `AgentRuntime::new_headless` — UI ops degrade deterministically.
    pub fn new_headless(data_dir: std::path::PathBuf) -> Self {
        Self::new(RuntimeEnv::headless(data_dir))
    }

    /// Start a run context. If the run id is already live (a session view
    /// re-opening an in-progress run), the existing handle is returned —
    /// the caller re-attaches via `tm_attach_run`. A TORN-DOWN id is
    /// never reattached: its worker is mid-exit, and reattaching would
    /// resurrect a corpse (empty stage, then a stale "torn down" settle
    /// killing the fresh view). The dying run is marked superseded and
    /// replaced with a fresh worker; the exiting worker's cleanup is
    /// identity-guarded and leaves the replacement alone.
    pub fn start(&self, spec: StartSpec) -> Result<RunHandle, String> {
        let gen = self
            .inner
            .next_gen
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        {
            let mut runs = self.inner.runs.lock();
            if let Some(live) = runs.get(&spec.run_id) {
                if !live.shared.torn_down.load(std::sync::atomic::Ordering::Relaxed) {
                    return Ok(RunHandle {
                        run_id: spec.run_id,
                        worker_tx: live.worker_tx.clone(),
                        shared: live.shared.clone(),
                    });
                }
                // Teardown in flight, worker not exited yet: retire it.
                live.shared
                    .superseded
                    .store(true, std::sync::atomic::Ordering::Relaxed);
                runs.remove(&spec.run_id);
            }
        }

        let (worker_tx, rx) = std::sync::mpsc::channel::<WorkerMsg>();
        let shared = RunShared::new(
            spec.run_id.clone(),
            spec.kind.clone(),
            spec.title.clone(),
            self.inner.env.agent_dir.clone(),
            self.inner.env.state_dir.clone(),
            spec.mode,
            self.inner.op_tx.clone(),
            worker_tx.clone(),
            gen,
            spec.setup,
        );

        let worker_spec = worker::WorkerSpec {
            kind: spec.kind,
            run_id: spec.run_id.clone(),
            title: spec.title,
            body: spec.body,
            entry_path: spec.entry_path,
            vars: spec.vars,
            body_first_line: spec.body_first_line,
            shared: shared.clone(),
            rx,
        };

        let registry = self.inner.clone();
        let run_id_cleanup = spec.run_id.clone();
        let shared_cleanup = shared.clone();
        std::thread::Builder::new()
            .name(format!("js-{run_id_cleanup}"))
            .spawn(move || {
                let result = worker::run_worker(worker_spec);
                // Run-end cleanup BEFORE the settle report is published:
                // a `join()`ing test (which wakes on the report) must
                // never observe the run still registered or its `tm:db`
                // pool still alive. The registry removal is
                // identity-guarded: a newer run may have replaced this
                // one under the same id (resume racing this teardown) —
                // the replacement's entry must survive.
                let mut replaced = false;
                {
                    let mut runs = registry.runs.lock();
                    match runs.get(&run_id_cleanup) {
                        Some(current) if Arc::ptr_eq(&current.shared, &shared_cleanup) => {
                            runs.remove(&run_id_cleanup);
                        }
                        Some(_) => replaced = true,
                        None => {}
                    }
                }
                if !replaced {
                    // A play parked on a `started` report that can no
                    // longer arrive dies with the run, not with the
                    // process.
                    pending_starts().lock().remove(&run_id_cleanup);
                    // An onboarding run rewrites the prompt store
                    // (`tm:setup`): whatever it wrote is live now, so the
                    // webview rebuilds its cached system prompt — also
                    // when the view hosting the run is already gone.
                    if shared_cleanup.kind == RunKind::Onboarding {
                        if let RunMode::Attached(app) = &shared_cleanup.mode {
                            use tauri::Emitter;
                            let _ = app.emit(crate::PROMPT_INPUTS_CHANGED, ());
                        }
                    }
                }
                // The run's `tm:db` connections die with it (natural
                // settle and consumed teardown; `give_up_blocking` calls
                // `drop_run_dbs` itself — it cannot rely on this thread,
                // which a stuck worker never reaches, §3.3).
                // Generation-scoped either way: a replaced run's exit
                // leaves the replacement's pool alone.
                ops::drop_run_dbs(&run_id_cleanup, shared_cleanup.gen);
                if let Ok(info) = &result {
                    // A panic is caught by `run_worker` as a Failure that
                    // never got its `tm-run-settled` (the body had left
                    // the reporting path) — the view still gets its
                    // answer.
                    if let SettleOutcome::Failure(reason) = &info.outcome {
                        worker::settle_unreported(&shared_cleanup, &run_id_cleanup, reason);
                    }
                    worker::publish_settle(&shared_cleanup, info.clone());
                } else if let Err(reason) = &result {
                    // The engine itself failed (init, job queue): no body
                    // ever ran to report it.
                    worker::settle_unreported(&shared_cleanup, &run_id_cleanup, reason);
                }
                result
            })
            .map_err(|e| format!("failed to spawn run thread: {e}"))?;

        self.inner.runs.lock().insert(
            spec.run_id.clone(),
            LiveRun {
                worker_tx: worker_tx.clone(),
                shared: shared.clone(),
            },
        );

        Ok(RunHandle {
            run_id: spec.run_id,
            worker_tx,
            shared,
        })
    }

    /// Teardown without an engine fail (navigation / app close). The
    /// worker reports the abandonment itself (`tm-run-settled` with
    /// `ok: false, reason: "torn down"`, unless something already
    /// settled the run).
    pub fn teardown(&self, run_id: &str) -> Result<(), String> {
        let runs = self.inner.runs.lock();
        let live = runs
            .get(run_id)
            .ok_or_else(|| format!("no live run `{run_id}`"))?;
        live.shared.torn_down.store(true, std::sync::atomic::Ordering::Relaxed);
        live.worker_tx
            .send(WorkerMsg::Teardown)
            .map_err(|_| format!("run `{run_id}` worker disconnected"))?;
        // A play that never got its `started` report must not outlive
        // the run in the pending-start registry.
        pending_starts().lock().remove(run_id);
        Ok(())
    }

    /// Teardown + engine fail path (give up). Runs the failure engine
    /// path synchronously (blocking DB work on the caller's async
    /// runtime — commands call this from `spawn_blocking`).
    pub fn give_up_blocking(&self, run_id: &str, app: Option<&tauri::AppHandle>) -> Result<crate::schedule::RunOutcome, String> {
        let (shared, gen, agent_dir, state_dir) = {
            let runs = self.inner.runs.lock();
            let live = runs
                .get(run_id)
                .ok_or_else(|| format!("no live run `{run_id}`"))?;
            let shared = live.shared.clone();
            (shared.clone(), shared.gen, live.shared.agent_dir.clone(), live.shared.state_dir.clone())
        };
        // Mark first so the worker's teardown exit never double-reports.
        shared.settled_emitted.store(true, std::sync::atomic::Ordering::Relaxed);
        shared.torn_down.store(true, std::sync::atomic::Ordering::Relaxed);
        let _ = shared.worker_tx.send(WorkerMsg::Teardown);
        drop(shared);
        // Close the run's `tm:db` connections HERE, not via the worker:
        // a body parked in a synchronous loop never consumes `Teardown`
        // and never exits, so DELETE-mode connections (and their file
        // handles) would outlive the run exactly when it misbehaved
        // most (§3.3). Generation-scoped: a replaced run leaves its
        // replacement's pool alone.
        ops::drop_run_dbs(run_id, gen);
        // Same purge as `teardown`: a parked pending start must not
        // outlive the run.
        pending_starts().lock().remove(run_id);

        let outcome = crate::schedule::fail_run_inner(&agent_dir, &state_dir, app, run_id)?;
        Ok(outcome)
    }

    /// The runtime's environment (paths) — internal wiring.
    pub fn env(&self) -> &RuntimeEnv {
        &self.inner.env
    }

    /// Test-only liveness probe: how many run contexts are registered.
    #[cfg(test)]
    pub fn live_run_count(&self) -> usize {
        self.inner.runs.lock().len()
    }

    /// The run's shared state while it is live — settle polling (the
    /// `js` builtin waits on `shared.settle`).
    pub fn run_shared(&self, run_id: &str) -> Option<std::sync::Arc<ops::RunShared>> {
        self.inner.runs.lock().get(run_id).map(|live| live.shared.clone())
    }
}

/// A handle to a started run: the message route plus (for the starter)
/// the thread join. Dropping it does NOT tear the run down.
pub struct RunHandle {
    pub run_id: String,
    pub worker_tx: std::sync::mpsc::Sender<WorkerMsg>,
    pub shared: Arc<RunShared>,
}

impl RunHandle {
    /// Wait for the run to settle and take its report (tests).
    pub fn join(self) -> Result<SettleInfo, String> {
        let mut guard = self
            .shared
            .settle
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        while guard.is_none() {
            guard = self
                .shared
                .settle_cv
                .wait(guard)
                .unwrap_or_else(|e| e.into_inner());
        }
        Ok(guard.take().expect("settled while held"))
    }

    /// Send a message into the worker (tests drive widget/audio reports).
    pub fn send(&self, msg: WorkerMsg) -> Result<(), String> {
        self.worker_tx
            .send(msg)
            .map_err(|_| "worker disconnected".to_string())
    }
}

// ── Dispatcher-side registries ──────────────────────────────────────────────

pub(crate) fn register_pending_start(
    run_id: &str,
    handle: &str,
    op_id: u64,
    tree: audio::PreparedScript,
) {
    pending_starts()
        .lock()
        .entry(run_id.to_string())
        .or_default()
        .insert(handle.to_string(), PendingStart { op_id, tree });
}

// ============================================================================
// Webview → Rust commands
// ============================================================================

fn runtime(state: &State<'_, crate::AppState>) -> Result<Arc<RuntimeInner>, String> {
    state
        .js
        .inner_ref()
        .ok_or_else(|| "script runtime unavailable".to_string())
}

impl Runtime {
    /// Interior access for the command layer.
    fn inner_ref(&self) -> Option<Arc<RuntimeInner>> {
        Some(self.inner.clone())
    }
}

/// Late attach: everything a renderer needs to catch up (session open,
/// screen navigation, program overlay). Renderers apply ops in seq
/// order and re-sync from this snapshot after any gap.
#[tauri::command]
pub async fn tm_attach_run(
    run_id: String,
    state: State<'_, crate::AppState>,
) -> Result<Snapshot, String> {
    let inner = runtime(&state)?;
    let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
    let live = {
        let runs = inner.runs.lock();
        runs.get(&run_id)
            .ok_or_else(|| format!("no live run `{run_id}`"))?
            .worker_tx
            .clone()
    };
    live.send(WorkerMsg::GetSnapshot { reply: reply_tx })
        .map_err(|_| "run worker disconnected".to_string())?;
    tokio::time::timeout(std::time::Duration::from_secs(2), reply_rx)
        .await
        .map_err(|_| "run snapshot timed out".to_string())?
        .map_err(|_| "run worker dropped the snapshot".to_string())
}

/// Widget event → run store (queues/resolves `once`, fans to `on`).
#[tauri::command]
pub fn tm_widget_event(
    run_id: String,
    widget_id: String,
    event: String,
    payload: Option<Value>,
    state: State<'_, crate::AppState>,
) -> Result<(), String> {
    let inner = runtime(&state)?;
    let runs = inner.runs.lock();
    let live = runs
        .get(&run_id)
        .ok_or_else(|| format!("no live run `{run_id}`"))?;
    live.worker_tx
        .send(WorkerMsg::WidgetEvent {
            widget_id,
            event,
            payload: payload.unwrap_or(Value::Null),
        })
        .map_err(|_| "run worker disconnected".to_string())
}

/// Script-visible state snapshot → worker cache (`w.state`).
#[tauri::command]
pub fn tm_widget_state(
    run_id: String,
    widget_id: String,
    state: serde_json::Map<String, Value>,
    app_state: State<'_, crate::AppState>,
) -> Result<(), String> {
    let inner = runtime(&app_state)?;
    let runs = inner.runs.lock();
    let live = runs
        .get(&run_id)
        .ok_or_else(|| format!("no live run `{run_id}`"))?;
    live.worker_tx
        .send(WorkerMsg::WidgetState { widget_id, state })
        .map_err(|_| "run worker disconnected".to_string())
}

/// Widget completion → resolves `w.done`.
#[tauri::command]
pub fn tm_widget_done(
    run_id: String,
    widget_id: String,
    value: Option<Value>,
    state: State<'_, crate::AppState>,
) -> Result<(), String> {
    let inner = runtime(&state)?;
    let runs = inner.runs.lock();
    let live = runs
        .get(&run_id)
        .ok_or_else(|| format!("no live run `{run_id}`"))?;
    live.worker_tx
        .send(WorkerMsg::WidgetDone {
            widget_id,
            value: value.unwrap_or(Value::Null),
        })
        .map_err(|_| "run worker disconnected".to_string())
}

/// The audio manager reports: started/ended/error/node/position (~5 Hz).
#[tauri::command]
pub fn tm_audio_event(
    run_id: String,
    handle: String,
    event: String,
    position: Option<f64>,
    name: Option<String>,
    state: State<'_, crate::AppState>,
) -> Result<(), String> {
    let inner = runtime(&state)?;
    // `started` resolves the pending play op via the pending-start
    // registry (the tree lives Rust-side; the webview only reports).
    if event == "started" {
        let pending = {
            let mut starts = pending_starts().lock();
            starts.get_mut(&run_id).and_then(|m| m.remove(&handle))
        };
        let runs = inner.runs.lock();
        let live = runs
            .get(&run_id)
            .ok_or_else(|| format!("no live run `{run_id}`"))?;
        if let Some(pending) = pending {
            let _ = live.worker_tx.send(WorkerMsg::AudioStarted {
                op_id: pending.op_id,
                handle,
                tree: pending.tree,
            });
        }
        return Ok(());
    }
    let kind = match event.as_str() {
        "ended" => AudioEventKind::Ended,
        "error" => AudioEventKind::Error(name.unwrap_or_else(|| "playback error".into())),
        "node" => AudioEventKind::Node(name.unwrap_or_default()),
        "position" => AudioEventKind::Position,
        other => return Err(format!("unknown audio event `{other}`")),
    };
    let runs = inner.runs.lock();
    let live = runs
        .get(&run_id)
        .ok_or_else(|| format!("no live run `{run_id}`"))?;
    live.worker_tx
        .send(WorkerMsg::AudioEvent { handle, event: kind, position })
        .map_err(|_| "run worker disconnected".to_string())
}

/// The webview registers a mounted audio surface (Stage/AudioStrip wire
/// this once their `tm-audio-op` listener is live). An attached run with
/// zero surfaces plays audio on the nominal clock, exactly like
/// headless: nothing would consume the play ops or ever report
/// `started`, so a play would park forever.
#[tauri::command]
pub fn tm_audio_attach(run_id: String, state: State<'_, crate::AppState>) -> Result<(), String> {
    bump_audio_sinks(&state, &run_id, 1)
}

/// The mirror of `tm_audio_attach` on surface unmount.
#[tauri::command]
pub fn tm_audio_detach(run_id: String, state: State<'_, crate::AppState>) -> Result<(), String> {
    bump_audio_sinks(&state, &run_id, -1)
}

fn bump_audio_sinks(
    state: &State<'_, crate::AppState>,
    run_id: &str,
    delta: i64,
) -> Result<(), String> {
    let inner = runtime(state)?;
    let runs = inner.runs.lock();
    let live = runs
        .get(run_id)
        .ok_or_else(|| format!("no live run `{run_id}`"))?;
    let sinks = &live.shared.audio_sinks;
    if delta >= 0 {
        sinks.fetch_add(delta as usize, std::sync::atomic::Ordering::Relaxed);
    } else {
        // Clamp at zero — a stray detach (run restarted, surface remount
        // racing the old unmount) must not underflow into a huge count
        // that would route audio to a webview that is not listening.
        let _ = sinks.fetch_update(
            std::sync::atomic::Ordering::Relaxed,
            std::sync::atomic::Ordering::Relaxed,
            |n| Some((n as i64 + delta).max(0) as usize),
        );
    }
    Ok(())
}

/// The chrome strip's audio controls, routed through Rust so `end`
/// settles exactly like the script's own ops.
#[tauri::command]
pub fn tm_audio_control(
    run_id: String,
    handle: String,
    op: String,
    name: Option<String>,
    value: Option<f64>,
    n: Option<i64>,
    state: State<'_, crate::AppState>,
) -> Result<(), String> {
    let inner = runtime(&state)?;
    let ctl = match op.as_str() {
        "pause" => AudioCtl::Pause,
        "resume" => AudioCtl::Resume,
        "stop" => AudioCtl::Stop,
        "seek" => AudioCtl::Seek,
        "loopZone" => AudioCtl::LoopZone,
        other => return Err(format!("unsupported chrome audio op `{other}`")),
    };
    let runs = inner.runs.lock();
    let live = runs
        .get(&run_id)
        .ok_or_else(|| format!("no live run `{run_id}`"))?;
    live.worker_tx
        .send(WorkerMsg::AudioCtl {
            handle,
            ctl,
            name,
            value,
            position: None,
            span: None,
            n,
        })
        .map_err(|_| "run worker disconnected".to_string())
}

/// Answers `tm-widget-request` (voice save round-trip).
#[tauri::command]
pub fn tm_widget_result(
    run_id: String,
    req_id: u64,
    ok: bool,
    path: Option<String>,
    error: Option<String>,
    state: State<'_, crate::AppState>,
) -> Result<(), String> {
    let inner = runtime(&state)?;
    let result = if ok {
        Ok(path.unwrap_or_default())
    } else {
        Err(error.unwrap_or_else(|| "save failed".into()))
    };
    let runs = inner.runs.lock();
    let live = runs
        .get(&run_id)
        .ok_or_else(|| format!("no live run `{run_id}`"))?;
    live.worker_tx
        .send(WorkerMsg::WidgetSaveResult { req_id, result })
        .map_err(|_| "run worker disconnected".to_string())
}

/// Teardown + engine fail path (give up). Replaces the frontend's old
/// `failRun` call for teardown-initiated gives-up.
#[tauri::command]
pub async fn tm_give_up(
    run_id: String,
    app: tauri::AppHandle,
    state: State<'_, crate::AppState>,
) -> Result<crate::schedule::RunOutcome, String> {
    let js = state.js.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let outcome = js.give_up_blocking(&run_id, Some(&app))?;
        // Emit the settle outcome the view listens for (the worker
        // stays silent — give-up marked the run reported).
        use tauri::Emitter;
        let _ = app.emit(
            "tm-run-settled",
            serde_json::json!({
                "run_id": run_id,
                "ok": false,
                "reason": "gave up",
                "lines": outcome.lines,
                "balance": outcome.balance,
            }),
        );
        Ok(outcome)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Teardown without an engine fail — navigation away from a live run.
#[tauri::command]
pub fn tm_teardown_run(
    run_id: String,
    state: State<'_, crate::AppState>,
) -> Result<(), String> {
    state.js.teardown(&run_id)
}
