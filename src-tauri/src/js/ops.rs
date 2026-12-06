//! The op bridge: host functions on the worker thread send
//! [`OpRequest`]s over an mpsc to tokio, and completions come back as
//! [`WorkerMsg::OpCompleted`] messages on the run's worker channel. Ops
//! are the async half of the runtime — everything that touches timers,
//! the filesystem, SQLite, the render engine, or the webview.
//!
//! Dispatch is per-op concurrent: the dispatcher spawns one task per
//! request, so one run's long `wait` never queues behind another run's
//! render. Blocking work (rusqlite, the TTS engine, manifest IO) runs on
//! `spawn_blocking`.
//!
//! Rust-owned timing, debug-time-machine aware: `wait` computes its
//! deadline as `debug_time::now() + secs` and re-checks it on a sliced
//! sleep loop (each slice sleeps `min(remaining, 1s)` on
//! `tokio::time::sleep`, then re-reads the shifted clock), so a debug
//! time-machine skip fast-forwards pending waits exactly like it moves
//! window/lapse logic. In release builds the offset is const-0 and the
//! loop is just a sleep. The headless audio nominal clock (below) uses
//! the same clock.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use serde_json::{Map, Value};

use super::audio::PreparedScript;

// ============================================================================
// Run-shared state (Send + Sync — the only run data non-worker threads see)
// ============================================================================

/// Whether a run renders in a webview (`Attached`) or runs without any
/// Tauri app at all (`Headless` — the cold path). UI ops degrade
/// deterministically headless.
#[derive(Clone)]
pub enum RunMode {
    Attached(tauri::AppHandle),
    Headless,
}

/// The kind of run context — decides what the engine settle callback
/// does when the body settles.
#[derive(Clone, Debug, PartialEq)]
pub enum RunKind {
    Routine,
    Task,
    /// `js/*.js` programs: no occurrence, no success/failure actions —
    /// the settle path is log-only (`engine_settle`, `js/worker.rs`).
    Program,
    /// `screens/*.js` screens: stay-mounted UI contexts (§7) — the
    /// settle path records nothing at all (`engine_settle`).
    Screen,
    /// The framework's onboarding script (`onboarding.js` at the sandbox
    /// root): always attached (setup is a UI concept), no occurrence and
    /// no actions — the settle is log-only (`engine_settle`), and it is
    /// the ONE run kind that may import `tm:setup` (`RunShared::setup`).
    Onboarding,
}

impl RunKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            RunKind::Routine => "routine",
            RunKind::Task => "task",
            RunKind::Program => "program",
            RunKind::Screen => "screen",
            RunKind::Onboarding => "onboarding",
        }
    }
}

pub use crate::package_manifest::LoadedPart;

/// The `tm:setup` backing — present on onboarding runs ONLY. Everything
/// the module's ops need that no other run may touch: the installed
/// framework's kept package (what `load` copies from and `unload` reads),
/// the prompt store, and the installed-framework record both update.
pub struct SetupEnv {
    /// The kept package of the installed framework
    /// (`package_import::installed_pkg_dir`).
    pub package_dir: PathBuf,
    /// `<data_dir>/prompts` — the prompt store `*Prompt` ops address.
    pub prompts_root: PathBuf,
    /// `<data_dir>` — holds `framework.json`, which `load`/`unload` update.
    pub data_dir: PathBuf,
    /// The manifest's `preserve` globs — honoured by `load`/`unload`
    /// exactly like the install merge.
    pub preserve: Vec<String>,
    /// `{ id, name, version, description }` of the framework being set up.
    pub framework: Value,
    /// The installed selection — the parts loaded so far, in load order.
    /// Opens on the installed record's list, so a re-run sees what an
    /// earlier setup left. Also the op-level lock: a `load`/`unload`
    /// holds it for its whole file pass so concurrent calls serialize
    /// instead of racing on the record file.
    pub loaded: parking_lot::Mutex<Vec<LoadedPart>>,
}

impl SetupEnv {
    pub fn new(
        package_dir: PathBuf,
        prompts_root: PathBuf,
        data_dir: PathBuf,
        preserve: Vec<String>,
        framework: Value,
    ) -> Self {
        Self {
            package_dir,
            prompts_root,
            data_dir,
            preserve,
            framework,
            loaded: parking_lot::Mutex::new(Vec::new()),
        }
    }
}

/// Per-run state shared between the worker thread and the async side.
pub struct RunShared {
    pub run_id: String,
    pub kind: RunKind,
    pub title: String,
    pub agent_dir: PathBuf,
    pub state_dir: PathBuf,
    pub mode: RunMode,
    /// Op requests out (worker → dispatcher).
    pub op_tx: tokio::sync::mpsc::UnboundedSender<OpRequest>,
    /// Messages in (dispatcher / commands → worker).
    pub worker_tx: std::sync::mpsc::Sender<WorkerMsg>,
    next_op_id: AtomicU64,
    /// Per-run monotonic event `seq` (widget + audio ops share it).
    seq: AtomicU64,
    /// The first `fail(reason)` wins, even if the body catches it and
    /// resolves anyway (the old runtime's `failReason`).
    fail_reason: parking_lot::Mutex<Option<String>>,
    /// Set once a settle outcome has been emitted for this run, so the
    /// give-up path and the worker's own teardown never double-report.
    pub settled_emitted: AtomicBool,
    /// Set on teardown — nominal audio drivers stop themselves.
    pub torn_down: AtomicBool,
    /// Set when a newer run context replaced this one under the same
    /// `run_id` (resume racing a mid-teardown worker): the dying worker
    /// must not emit `tm-run-settled` — the id now belongs to the
    /// replacement, and a stale "torn down" would settle its view.
    pub superseded: AtomicBool,
    /// Generation token, unique per `Runtime::start` call. Scopes the
    /// `tm:db` pools (and any other per-`run_id` global registries) so a
    /// replaced run's cleanup can never touch the replacement's state.
    pub gen: u64,
    /// Mounted webview audio surfaces (Stage/AudioStrip register via
    /// `tm_audio_attach`): an attached run with zero surfaces plays on
    /// the nominal clock — nothing would consume its play ops or ever
    /// report `started`.
    pub audio_sinks: std::sync::atomic::AtomicUsize,
    /// The worker's settle report, published at thread exit (tests wait
    /// on the condvar via `RunHandle::join`).
    pub settle: std::sync::Mutex<Option<super::worker::SettleInfo>>,
    pub settle_cv: std::sync::Condvar,
    /// The `tm:setup` backing — `Some` on onboarding runs only (it is
    /// what makes that module importable; see [`SetupEnv`]).
    pub setup: Option<Arc<SetupEnv>>,
}

impl RunShared {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        run_id: String,
        kind: RunKind,
        title: String,
        agent_dir: PathBuf,
        state_dir: PathBuf,
        mode: RunMode,
        op_tx: tokio::sync::mpsc::UnboundedSender<OpRequest>,
        worker_tx: std::sync::mpsc::Sender<WorkerMsg>,
        gen: u64,
        setup: Option<Arc<SetupEnv>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            run_id,
            kind,
            title,
            agent_dir,
            state_dir,
            mode,
            op_tx,
            worker_tx,
            next_op_id: AtomicU64::new(1),
            seq: AtomicU64::new(1),
            fail_reason: parking_lot::Mutex::new(None),
            settled_emitted: AtomicBool::new(false),
            torn_down: AtomicBool::new(false),
            superseded: AtomicBool::new(false),
            gen,
            audio_sinks: std::sync::atomic::AtomicUsize::new(0),
            settle: std::sync::Mutex::new(None),
            settle_cv: std::sync::Condvar::new(),
            setup,
        })
    }

    pub fn next_op_id(&self) -> u64 {
        self.next_op_id.fetch_add(1, Ordering::Relaxed)
    }

    pub fn next_seq(&self) -> u64 {
        self.seq.fetch_add(1, Ordering::Relaxed)
    }

    /// Record the run's failure reason (first call wins).
    pub fn set_fail(&self, reason: String) {
        let mut guard = self.fail_reason.lock();
        if guard.is_none() {
            *guard = Some(reason);
        }
    }

    pub fn fail_reason(&self) -> Option<String> {
        self.fail_reason.lock().clone()
    }

    pub fn is_attached(&self) -> bool {
        matches!(self.mode, RunMode::Attached(_))
    }

    /// Emit a Tauri event (no-op headless).
    pub fn emit(&self, event: &str, payload: Value) {
        if let RunMode::Attached(app) = &self.mode {
            use tauri::Emitter;
            let _ = app.emit(event, payload);
        }
    }

    /// `tm-widget-op` / `tm-audio-op` share the per-run seq counter.
    pub fn emit_seq(&self, event: &str, mut payload: Map<String, Value>) {
        payload.insert("run_id".into(), Value::String(self.run_id.clone()));
        payload.insert(
            "seq".into(),
            Value::Number(serde_json::Number::from(self.next_seq())),
        );
        self.emit(event, Value::Object(payload));
    }
}

// ============================================================================
// The wire
// ============================================================================

/// An op the async side executes for the worker.
pub enum OpKind {
    /// `wait(seconds)` — debug-time-aware sliced sleep.
    Wait { secs: f64 },
    /// `log(feature, action, details?)` — activity DB.
    Log { feature: String, action: String, details: Option<Value> },
    /// `notify(text)` — `v2-notify` toast (attached) + activity log.
    Notify { text: String },
    /// `audio.prepare(src)` — manifest pipeline, no playback.
    AudioPrepare { src: String },
    /// `audio.play(src)` — pipeline + start playback. `handle` is the id
    /// the worker minted for the resulting handle object.
    AudioPlay { src: String, handle: String },
    /// Handle control delivery: emits `tm-audio-op` when attached,
    /// drives the nominal clock when headless. `position`/`span` carry
    /// the worker-side seek/loopZone math (the worker owns the tree).
    AudioControl {
        handle: String,
        ctl: AudioCtl,
        name: Option<String>,
        value: Option<f64>,
        /// Seek target offset / loopZone zone offset (nominal seconds).
        position: Option<f64>,
        /// LoopZone: one pass of the zone (nominal seconds).
        span: Option<f64>,
        /// LoopZone pass count (`None` = until stop/seek).
        n: Option<i64>,
    },
    /// `w.save(name)` (voice round-trip) — `tm-widget-request` to the
    /// mounted voice widget, answered by a `tm_widget_result` invoke.
    WidgetSave { widget_id: String, name: String },
    // ── tm:fs (§3.1/§3.3) — every path jailed under the sandbox root ──
    FsReadText { path: String },
    FsWriteText { path: String, contents: String },
    FsAppendText { path: String, contents: String },
    /// Resolves `OpValue::Bytes` — bytes never ride the JSON envelope.
    FsReadBytes { path: String },
    /// The bytes arrive on `OpRequest._bytes` (the side-channel this op
    /// set is the first user of).
    FsWriteBytes { path: String },
    /// `None` lists the sandbox root.
    FsList { path: Option<String> },
    FsMkdir { path: String },
    /// Recursive for dirs.
    FsRemove { path: String },
    /// Both ends are jailed; either end on an app-managed path refuses.
    FsMove { from: String, to: String },
    /// The destination is checked against app-managed paths (the source
    /// is just read).
    FsCopy { from: String, to: String },
    FsExists { path: String },
    // ── tm:db (§3.3) — rusqlite, one engine per file, DELETE pinned ────
    /// `handle` is the worker-minted id the Database object binds to;
    /// the connection lands in the per-run dispatcher-side pool.
    DbOpen { path: String, readonly: bool, handle: String },
    DbQuery { handle: String, sql: String, params: Vec<Value> },
    DbExec { handle: String, sql: String, params: Vec<Value> },
    DbClose { handle: String },
    // ── tm:data (§3.1) — engine-curated reads, schema stays private ────
    DataPoints { days: Option<f64> },
    DataOccurrences { container: String, limit: Option<f64> },
    DataGoalProgress { template: String, days: Option<f64> },
    DataChastity,
    DataToday,
    /// The typed inventory: owned items / the item-type document.
    DataItems,
    DataItemTypes,
    // ── tm:fs user-file exchange (needs the app UI; rejects headless) ──
    /// System open dialog → the picked file's bytes + UTF-8 text, or
    /// `null` when the user cancelled. `filters` are `(name, extensions)`.
    FsImportFile { filters: Vec<(String, Vec<String>)> },
    /// Hand a file to the user: save dialog (desktop) / share sheet
    /// (Android). Text contents ride in `text`; bytes on the side channel.
    FsExportFile { name: String, text: Option<String>, mime: Option<String> },
    // ── tm:setup (onboarding runs ONLY — `RunShared::setup`) ───────────
    /// Part folders the staged framework package ships besides `base`.
    SetupParts,
    /// Parts (and filters) loaded so far.
    SetupLoaded,
    /// Copy a part of the staged package into the install, optionally
    /// limited to a destination-relative glob.
    SetupLoad { part: String, filter: Option<String> },
    SetupUnload { part: String, filter: Option<String> },
    // The prompt store (`<data_dir>/prompts` — outside the sandbox).
    PromptList { path: Option<String> },
    PromptRead { path: String },
    PromptWrite { path: String, contents: String },
    PromptAppend { path: String, contents: String },
    PromptEdit { path: String, old: String, new: String, all: bool },
    PromptRemove { path: String },
    // ── tm:agent (§9.3) ────────────────────────────────────────────────
    /// Same queue the `agent {message}` action uses (AGENT_WAKE hook).
    AgentWake { message: String },
    /// Constrained classifier over the provider layer; never errors —
    /// falls back to deterministic constants (see `agent/decide.rs`).
    AgentDecide { req: Value },
}

/// Handle-control ops (both the script's methods and the chrome strip).
#[derive(Clone, Debug, PartialEq)]
pub enum AudioCtl {
    Pause,
    Resume,
    Stop,
    SetVolume,
    SetSpeed,
    Seek,
    LoopZone,
}

impl AudioCtl {
    pub fn as_str(&self) -> &'static str {
        match self {
            AudioCtl::Pause => "pause",
            AudioCtl::Resume => "resume",
            AudioCtl::Stop => "stop",
            AudioCtl::SetVolume => "setVolume",
            AudioCtl::SetSpeed => "setSpeed",
            AudioCtl::Seek => "seek",
            AudioCtl::LoopZone => "loopZone",
        }
    }
}

/// What an op completes with. JSON for almost everything; bytes for the
/// `tm:fs` byte APIs (arbitrary bytes never ride the JSON envelope).
pub enum OpValue {
    Json(Value),
    Bytes(Vec<u8>),
    /// A JSON object plus a byte block the worker attaches to it as the
    /// `bytes` property (`importFile`'s `{ name, text, bytes }` — the
    /// text half is JSON, the bytes ride the side channel).
    JsonWithBytes(Value, Vec<u8>),
}

/// Worker-bound messages: op completions, webview reports, snapshots,
/// teardown.
pub enum WorkerMsg {
    OpCompleted { op_id: u64, result: Result<OpValue, String> },
    /// `audio.play` reached audibility: the worker registers the handle
    /// entry (tree included) and resolves the pending play promise with
    /// the handle object.
    AudioStarted { op_id: u64, handle: String, tree: PreparedScript },
    AudioEvent { handle: String, event: AudioEventKind, position: Option<f64> },
    WidgetEvent { widget_id: String, event: String, payload: Value },
    WidgetState { widget_id: String, state: Map<String, Value> },
    WidgetDone { widget_id: String, value: Value },
    /// `tm_widget_result` — `req_id` is the pending save op's id.
    WidgetSaveResult { req_id: u64, result: Result<String, String> },
    /// `tm:db.open` succeeded: the connection is pooled dispatcher-side;
    /// the worker builds the `Database` object and resolves the op.
    DbOpened { op_id: u64, handle: String },
    /// Chrome-strip control (same handling as the script-side ops).
    AudioCtl {
        handle: String,
        ctl: AudioCtl,
        name: Option<String>,
        value: Option<f64>,
        position: Option<f64>,
        span: Option<f64>,
        n: Option<i64>,
    },
    GetSnapshot { reply: tokio::sync::oneshot::Sender<Snapshot> },
    Teardown,
}

/// Webview-reported audio events (`tm_audio_event`).
#[derive(Clone, Debug)]
pub enum AudioEventKind {
    Started,
    Ended,
    Error(String),
    Node(String),
    Position,
}

/// The `tm_attach_run` snapshot: everything a late-attaching renderer
/// needs to catch up.
#[derive(Clone, Debug, serde::Serialize)]
pub struct Snapshot {
    pub seq: u64,
    pub records: Vec<Value>,
    pub audio: Vec<Value>,
}

/// One op request, worker → dispatcher.
pub struct OpRequest {
    pub run: Arc<RunShared>,
    pub op_id: u64,
    pub kind: OpKind,
    pub args: Value,
    /// The bytes side-channel (`tm:fs`'s `writeBytes` is its user).
    pub _bytes: Option<Vec<u8>>,
}

// ============================================================================
// Dispatcher
// ============================================================================

/// Everything the async side needs to execute ops.
#[derive(Clone)]
pub struct RuntimeEnv {
    pub app: Option<tauri::AppHandle>,
    pub data_dir: PathBuf,
    pub agent_dir: PathBuf,
    pub state_dir: PathBuf,
    pub tracks_dir: PathBuf,
    pub model_dir: PathBuf,
    pub renderer: Arc<parking_lot::Mutex<Option<crate::audio_renderer::AudioRenderer>>>,
}

impl RuntimeEnv {
    pub fn headless(data_dir: PathBuf) -> Self {
        Self {
            app: None,
            data_dir: data_dir.clone(),
            agent_dir: data_dir.join("agent_data"),
            state_dir: data_dir.join("state"),
            tracks_dir: data_dir.join("tracks"),
            model_dir: data_dir.join("model"),
            renderer: Arc::new(parking_lot::Mutex::new(None)),
        }
    }
}

/// Spawn the op dispatcher onto the Tauri async runtime. Every request
/// gets its own task; the dispatcher itself only routes.
pub fn spawn_dispatcher(env: RuntimeEnv, mut rx: tokio::sync::mpsc::UnboundedReceiver<OpRequest>) {
    tauri::async_runtime::spawn(async move {
        while let Some(req) = rx.recv().await {
            let env = env.clone();
            tauri::async_runtime::spawn(async move {
                dispatch_op(env, req).await;
            });
        }
    });
}

async fn dispatch_op(env: RuntimeEnv, req: OpRequest) {
    match req.kind {
        OpKind::Wait { secs } => {
            let result = sliced_sleep(secs).await;
            complete(&req.run, req.op_id, result);
        }
        OpKind::Log { feature, action, details } => {
            let agent_dir = req.run.agent_dir.clone();
            let detail = details.map(json_detail_string);
            let result = tauri::async_runtime::spawn_blocking(move || {
                let detail = detail.unwrap_or_default();
                crate::schedule::log_activity(&agent_dir, &feature, &action, &detail);
            })
            .await
            .map_err(|e| e.to_string());
            complete(&req.run, req.op_id, result.map(|_| OpValue::Json(Value::Null)));
        }
        OpKind::Notify { text } => {
            let title = req.run.title.clone();
            let kind = req.run.kind.as_str();
            let agent_dir = req.run.agent_dir.clone();
            let logged = text.clone();
            let _ = tauri::async_runtime::spawn_blocking(move || {
                crate::schedule::log_activity(&agent_dir, kind, "notify", &logged);
            })
            .await;
            // The existing toast system: NoticeToasts listens for
            // `v2-notify` and renders it in-app (OS notification when
            // backgrounded). Headless runs degrade to the log line above.
            req.run.emit(
                "v2-notify",
                serde_json::json!({ "title": title, "body": text }),
            );
            complete(&req.run, req.op_id, Ok(OpValue::Json(Value::Null)));
        }
        OpKind::AudioPrepare { src } => {
            let env2 = env.clone();
            let src2 = src.clone();
            let run = req.run.clone();
            let result = tauri::async_runtime::spawn_blocking(move || {
                if run.is_attached() {
                    // The preparing chrome row appears the moment the
                    // pipeline starts (attached only — there is no chrome
                    // headless).
                    run.emit_seq(
                        "tm-audio-op",
                        Map::from_iter([
                            ("op".into(), Value::String("prepare".into())),
                            ("handle".into(), Value::Null),
                            ("src".into(), Value::String(src2.clone())),
                        ]),
                    );
                }
                ensure_manifest(&env2, &src2)
            })
            .await
            .map_err(|e| e.to_string());
            let result = match result {
                Ok(Ok(_)) => {
                    if req.run.is_attached() {
                        req.run.emit_seq(
                            "tm-audio-op",
                            Map::from_iter([
                                ("op".into(), Value::String("prepareDone".into())),
                                ("handle".into(), Value::Null),
                                ("src".into(), Value::String(src.clone())),
                            ]),
                        );
                    }
                    Ok(OpValue::Json(Value::Null))
                }
                Ok(Err(e)) => Err(e),
                Err(e) => Err(e),
            };
            complete(&req.run, req.op_id, result);
        }
        OpKind::AudioPlay { src, handle } => {
            let env2 = env.clone();
            let src2 = src.clone();
            let run = req.run.clone();
            let prepared = tauri::async_runtime::spawn_blocking(move || ensure_manifest(&env2, &src2))
                .await
                .map_err(|e| e.to_string());
            let prepared = match prepared {
                Ok(Ok(p)) => p,
                Ok(Err(e)) => return complete(&req.run, req.op_id, Err(e)),
                Err(e) => return complete(&req.run, req.op_id, Err(e)),
            };
            if run.is_attached() && run.audio_sinks.load(Ordering::Relaxed) > 0 {
                // The webview starts the walk and reports `started`; the
                // pending-start registry maps that report back to this op
                // + tree so the worker can build the handle object. Only
                // when an audio surface is mounted — a run nobody is
                // watching (a program started by the `js` action with no
                // run view open) would never get its `started`, so it
                // falls through to the nominal clock below; a handle
                // that starts nominal stays nominal.
                super::register_pending_start(&run.run_id, &handle, req.op_id, prepared.clone());
                run.emit_seq(
                    "tm-audio-op",
                    Map::from_iter([
                        ("op".into(), Value::String("play".into())),
                        ("handle".into(), Value::String(handle)),
                        ("src".into(), Value::String(src)),
                        ("args".into(), serde_json::json!({
                            "tree": prepared.tree_json,
                            "duration": if prepared.duration.is_finite() {
                                serde_json::json!(prepared.duration)
                            } else {
                                serde_json::json!(null)
                            },
                        })),
                    ]),
                );
            } else {
                // Headless, or attached with no mounted audio surface:
                // silent nominal clock. `end` resolves after the nominal
                // duration; marks/zones fire when the clock crosses
                // their offsets; pause/seek adjust the clock.
                spawn_nominal_driver(run.clone(), handle.clone(), prepared.clone());
                send_worker(
                    &run,
                    WorkerMsg::AudioStarted { op_id: req.op_id, handle, tree: prepared },
                );
            }
        }
        OpKind::AudioControl { handle, ctl, name, value, position, span, n } => {
            // A handle that started nominal (headless, or attached with
            // no audio surface at play time) stays nominal: its controls
            // go to the clock, never to a webview that has no entry for
            // it.
            let nominal = {
                let clocks = nominal_clocks().lock();
                clocks.contains_key(&nominal_key(&req.run.run_id, &handle))
            };
            if req.run.is_attached() && !nominal {
                let mut payload = Map::new();
                payload.insert("op".into(), Value::String(ctl.as_str().into()));
                payload.insert("handle".into(), Value::String(handle.clone()));
                let mut args = Map::new();
                if let Some(nm) = &name {
                    args.insert("name".into(), Value::String(nm.clone()));
                }
                if let Some(v) = value {
                    args.insert("value".into(), serde_json::json!(v));
                }
                if let Some(v) = position {
                    args.insert("position".into(), serde_json::json!(v));
                }
                if let Some(v) = n {
                    args.insert("n".into(), serde_json::json!(v));
                }
                if !args.is_empty() {
                    payload.insert("args".into(), Value::Object(args));
                }
                req.run.emit_seq("tm-audio-op", payload);
                complete(&req.run, req.op_id, Ok(OpValue::Json(Value::Null)));
            } else {
                nominal_ctl(&req.run, &handle, &ctl, position, span, n, value);
                complete(&req.run, req.op_id, Ok(OpValue::Json(Value::Null)));
            }
        }
        OpKind::WidgetSave { widget_id, name } => {
            if !req.run.is_attached() {
                complete(&req.run, req.op_id, Err("no live voice widget — headless run".into()));
                return;
            }
            // The req id IS the op id — the worker's pending map resolves
            // the promise when the tm_widget_result invoke lands.
            let req_id = req.op_id;
            req.run.emit(
                "tm-widget-request",
                serde_json::json!({
                    "run_id": req.run.run_id,
                    "widget_id": widget_id,
                    "op": "save",
                    "name": name,
                    "req_id": req_id,
                }),
            );
            // Completion arrives later as WidgetSaveResult; the promise
            // stays pending here.
        }
        // ── tm:fs ───────────────────────────────────────────────────────
        OpKind::FsReadText { path } => {
            let agent_dir = req.run.agent_dir.clone();
            let result = tauri::async_runtime::spawn_blocking(move || {
                let (abs, rel) = jail(&agent_dir, &path)?;
                let bytes = std::fs::read(&abs).map_err(|e| format!("read `{rel}`: {e}"))?;
                String::from_utf8(bytes)
                    .map(|s| OpValue::Json(Value::String(s)))
                    .map_err(|_| {
                        format!("`{rel}` is not valid UTF-8 — read it with readBytes")
                    })
            })
            .await
            .map_err(|e| e.to_string())
            .and_then(|r| r);
            complete(&req.run, req.op_id, result);
        }
        OpKind::FsWriteText { path, contents } => {
            let agent_dir = req.run.agent_dir.clone();
            let result = tauri::async_runtime::spawn_blocking(move || {
                write_jailed(&agent_dir, &path, contents.as_bytes())
            })
            .await
            .map_err(|e| e.to_string())
            .and_then(|r| r.map(|_| OpValue::Json(Value::Null)));
            complete(&req.run, req.op_id, result);
        }
        OpKind::FsAppendText { path, contents } => {
            let agent_dir = req.run.agent_dir.clone();
            let result = tauri::async_runtime::spawn_blocking(move || {
                let (abs, rel) = jail(&agent_dir, &path)?;
                ensure_writable_rel(&rel)?;
                use std::io::Write;
                if let Some(parent) = abs.parent() {
                    std::fs::create_dir_all(parent).map_err(|e| format!("mkdir: {e}"))?;
                }
                let mut f = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&abs)
                    .map_err(|e| format!("append `{rel}`: {e}"))?;
                f.write_all(contents.as_bytes())
                    .map_err(|e| format!("append `{rel}`: {e}"))
            })
            .await
            .map_err(|e| e.to_string())
            .and_then(|r| r.map(|_| OpValue::Json(Value::Null)));
            complete(&req.run, req.op_id, result);
        }
        OpKind::FsReadBytes { path } => {
            let agent_dir = req.run.agent_dir.clone();
            let result = tauri::async_runtime::spawn_blocking(move || {
                let (abs, rel) = jail(&agent_dir, &path)?;
                std::fs::read(&abs)
                    .map(OpValue::Bytes)
                    .map_err(|e| format!("read `{rel}`: {e}"))
            })
            .await
            .map_err(|e| e.to_string())
            .and_then(|r| r);
            complete(&req.run, req.op_id, result);
        }
        OpKind::FsWriteBytes { path } => {
            let agent_dir = req.run.agent_dir.clone();
            let bytes = req._bytes.clone().unwrap_or_default();
            let result = tauri::async_runtime::spawn_blocking(move || {
                write_jailed(&agent_dir, &path, &bytes)
            })
            .await
            .map_err(|e| e.to_string())
            .and_then(|r| r.map(|_| OpValue::Json(Value::Null)));
            complete(&req.run, req.op_id, result);
        }
        OpKind::FsList { path } => {
            let agent_dir = req.run.agent_dir.clone();
            let result = tauri::async_runtime::spawn_blocking(move || {
                list_entry_values(&agent_dir, path.as_deref())
                    .map(|entries| OpValue::Json(Value::Array(entries)))
            })
            .await
            .map_err(|e| e.to_string())
            .and_then(|r| r);
            complete(&req.run, req.op_id, result);
        }
        OpKind::FsMkdir { path } => {
            let agent_dir = req.run.agent_dir.clone();
            let result = tauri::async_runtime::spawn_blocking(move || {
                let (abs, rel) = jail(&agent_dir, &path)?;
                ensure_writable_rel(&rel)?;
                std::fs::create_dir_all(&abs).map_err(|e| format!("mkdir `{rel}`: {e}"))
            })
            .await
            .map_err(|e| e.to_string())
            .and_then(|r| r.map(|_| OpValue::Json(Value::Null)));
            complete(&req.run, req.op_id, result);
        }
        OpKind::FsRemove { path } => {
            let agent_dir = req.run.agent_dir.clone();
            let result = tauri::async_runtime::spawn_blocking(move || {
                let (abs, rel) = jail(&agent_dir, &path)?;
                ensure_writable_rel(&rel)?;
                if !abs.exists() {
                    return Err(format!("remove `{rel}`: no such file or directory"));
                }
                if abs.is_dir() {
                    std::fs::remove_dir_all(&abs)
                } else {
                    std::fs::remove_file(&abs)
                }
                .map_err(|e| format!("remove `{rel}`: {e}"))
            })
            .await
            .map_err(|e| e.to_string())
            .and_then(|r| r.map(|_| OpValue::Json(Value::Null)));
            complete(&req.run, req.op_id, result);
        }
        OpKind::FsMove { from, to } => {
            let agent_dir = req.run.agent_dir.clone();
            let result = tauri::async_runtime::spawn_blocking(move || {
                let (from_abs, from_rel) = jail(&agent_dir, &from)?;
                let (to_abs, to_rel) = jail(&agent_dir, &to)?;
                ensure_writable_rel(&from_rel)?;
                ensure_writable_rel(&to_rel)?;
                if !from_abs.exists() {
                    return Err(format!("move `{from_rel}`: no such file or directory"));
                }
                if let Some(parent) = to_abs.parent() {
                    std::fs::create_dir_all(parent).map_err(|e| format!("mkdir: {e}"))?;
                }
                std::fs::rename(&from_abs, &to_abs)
                    .map_err(|e| format!("move `{from_rel}` → `{to_rel}`: {e}"))
            })
            .await
            .map_err(|e| e.to_string())
            .and_then(|r| r.map(|_| OpValue::Json(Value::Null)));
            complete(&req.run, req.op_id, result);
        }
        OpKind::FsCopy { from, to } => {
            let agent_dir = req.run.agent_dir.clone();
            let result = tauri::async_runtime::spawn_blocking(move || {
                let (from_abs, from_rel) = jail(&agent_dir, &from)?;
                let (to_abs, to_rel) = jail(&agent_dir, &to)?;
                ensure_writable_rel(&to_rel)?;
                if !from_abs.exists() {
                    return Err(format!("copy `{from_rel}`: no such file or directory"));
                }
                if from_abs.is_dir() {
                    copy_dir(&from_abs, &to_abs)
                        .map_err(|e| format!("copy `{from_rel}` → `{to_rel}`: {e}"))
                } else {
                    if let Some(parent) = to_abs.parent() {
                        std::fs::create_dir_all(parent).map_err(|e| format!("mkdir: {e}"))?;
                    }
                    std::fs::copy(&from_abs, &to_abs)
                        .map(|_| ())
                        .map_err(|e| format!("copy `{from_rel}` → `{to_rel}`: {e}"))
                }
            })
            .await
            .map_err(|e| e.to_string())
            .and_then(|r| r.map(|_| OpValue::Json(Value::Null)));
            complete(&req.run, req.op_id, result);
        }
        OpKind::FsExists { path } => {
            let agent_dir = req.run.agent_dir.clone();
            let result = tauri::async_runtime::spawn_blocking(move || {
                let (abs, _) = jail(&agent_dir, &path)?;
                Ok(OpValue::Json(Value::Bool(abs.exists())))
            })
            .await
            .map_err(|e| e.to_string())
            .and_then(|r| r);
            complete(&req.run, req.op_id, result);
        }
        // ── tm:db ───────────────────────────────────────────────────────
        OpKind::DbOpen { path, readonly, handle } => {
            let agent_dir = req.run.agent_dir.clone();
            let run_id = req.run.run_id.clone();
            let result = tauri::async_runtime::spawn_blocking(move || {
                open_jailed_db(&agent_dir, &path, readonly)
            })
            .await
            .map_err(|e| e.to_string())
            .and_then(|r| r);
            match result {
                Ok(conn) => {
                    let gen = req.run.gen;
                    let mut stale = false;
                    {
                        let mut pools = db_pools().lock();
                        match pools.get_mut(&run_id) {
                            // This generation's pool: join it.
                            Some(pool) if pool.gen == gen => {
                                pool.conns.insert(
                                    handle.clone(),
                                    std::sync::Arc::new(parking_lot::Mutex::new(conn)),
                                );
                            }
                            // A pool from another generation belongs to the
                            // run that replaced this one — a stale open must
                            // not join it. Drop the connection (closing it)
                            // and report the run dead.
                            Some(_) => {
                                stale = true;
                                drop(conn);
                            }
                            // First open of this generation.
                            None => {
                                pools.insert(
                                    run_id.clone(),
                                    RunDbPool {
                                        gen,
                                        conns: HashMap::from([(
                                            handle.clone(),
                                            std::sync::Arc::new(parking_lot::Mutex::new(conn)),
                                        )]),
                                    },
                                );
                            }
                        }
                    }
                    if stale {
                        complete(
                            &req.run,
                            req.op_id,
                            Err("run replaced — database closed with it".into()),
                        );
                        return;
                    }
                    send_worker(
                        &req.run,
                        WorkerMsg::DbOpened { op_id: req.op_id, handle },
                    );
                }
                Err(e) => complete(&req.run, req.op_id, Err(e)),
            }
        }
        OpKind::DbQuery { handle, sql, params } => {
            db_query_op(&req.run, req.op_id, handle, sql, params, false).await;
        }
        OpKind::DbExec { handle, sql, params } => {
            db_query_op(&req.run, req.op_id, handle, sql, params, true).await;
        }
        OpKind::DbClose { handle } => {
            let removed = db_pools()
                .lock()
                .get_mut(&req.run.run_id)
                .filter(|pool| pool.gen == req.run.gen)
                .and_then(|pool| pool.conns.remove(&handle));
            match removed {
                Some(_) => complete(&req.run, req.op_id, Ok(OpValue::Json(Value::Null))),
                None => complete(
                    &req.run,
                    req.op_id,
                    Err(format!("database handle `{handle}` is closed")),
                ),
            }
        }
        // ── tm:data ─────────────────────────────────────────────────────
        OpKind::DataPoints { days } => {
            let state_dir = req.run.state_dir.clone();
            let result = tauri::async_runtime::spawn_blocking(move || {
                data_points(&state_dir, days)
            })
            .await
            .map_err(|e| e.to_string())
            .and_then(|r| r.map(OpValue::Json));
            complete(&req.run, req.op_id, result);
        }
        OpKind::DataOccurrences { container, limit } => {
            let state_dir = req.run.state_dir.clone();
            let result = tauri::async_runtime::spawn_blocking(move || {
                data_occurrences(&state_dir, &container, limit)
            })
            .await
            .map_err(|e| e.to_string())
            .and_then(|r| r.map(OpValue::Json));
            complete(&req.run, req.op_id, result);
        }
        OpKind::DataGoalProgress { template, days } => {
            let agent_dir = req.run.agent_dir.clone();
            let state_dir = req.run.state_dir.clone();
            let result = tauri::async_runtime::spawn_blocking(move || {
                data_goal_progress(&agent_dir, &state_dir, &template, days)
            })
            .await
            .map_err(|e| e.to_string())
            .and_then(|r| r.map(OpValue::Json));
            complete(&req.run, req.op_id, result);
        }
        OpKind::DataChastity => {
            let state_dir = req.run.state_dir.clone();
            let result = tauri::async_runtime::spawn_blocking(move || {
                Ok(data_chastity(&state_dir))
            })
            .await
            .map_err(|e| e.to_string())
            .and_then(|r| r.map(OpValue::Json));
            complete(&req.run, req.op_id, result);
        }
        OpKind::DataToday => {
            let agent_dir = req.run.agent_dir.clone();
            let state_dir = req.run.state_dir.clone();
            let result = tauri::async_runtime::spawn_blocking(move || data_today(&agent_dir, &state_dir))
                .await
                .map_err(|e| e.to_string())
                .and_then(|r| r.map(OpValue::Json));
            complete(&req.run, req.op_id, result);
        }
        OpKind::DataItems => {
            let state_dir = req.run.state_dir.clone();
            let result = tauri::async_runtime::spawn_blocking(move || {
                // The schema is bootstrapped at app start; a run against
                // a profile that has never opened the Inventory must not
                // be the first to find the table missing.
                let db = state_dir.join("inventory.db");
                crate::inventory::ensure_schema(&db)?;
                to_json_value(&crate::inventory::list_items(&db)?)
            })
            .await
            .map_err(|e| e.to_string())
            .and_then(|r| r.map(OpValue::Json));
            complete(&req.run, req.op_id, result);
        }
        OpKind::DataItemTypes => {
            let types = crate::item_types::TypesDoc::load(&req.run.agent_dir).to_json();
            complete(&req.run, req.op_id, Ok(OpValue::Json(types)));
        }
        // ── tm:fs: user-file exchange (the app UI's dialogs) ──────────
        OpKind::FsImportFile { filters } => {
            let Some(app) = env.app.clone() else {
                complete(
                    &req.run,
                    req.op_id,
                    Err("importFile needs the app UI — it is unavailable in headless runs".into()),
                );
                return;
            };
            let dialog_app = app.clone();
            let picked = tauri::async_runtime::spawn_blocking(move || -> Result<Option<String>, String> {
                use tauri_plugin_dialog::DialogExt;
                let mut dialog = dialog_app.dialog().file();
                for (name, extensions) in &filters {
                    let extensions: Vec<&str> = extensions.iter().map(String::as_str).collect();
                    dialog = dialog.add_filter(name, &extensions);
                }
                Ok(dialog
                    .blocking_pick_file()
                    .map(|p| crate::package_import::file_path_to_string(&p)))
            })
            .await
            .map_err(|e| e.to_string())
            .and_then(|r| r);
            let picked = match picked {
                Ok(Some(p)) => p,
                // Cancelled: `null`, not an error.
                Ok(None) => {
                    complete(&req.run, req.op_id, Ok(OpValue::Json(Value::Null)));
                    return;
                }
                Err(e) => {
                    complete(&req.run, req.op_id, Err(e));
                    return;
                }
            };
            let bytes = match crate::inventory::read_import_file_bytes(&app, &picked).await {
                Ok(b) => b,
                Err(e) => {
                    complete(&req.run, req.op_id, Err(e));
                    return;
                }
            };
            let name = picked
                .rsplit(['/', '\\'])
                .find(|s| !s.is_empty())
                .unwrap_or(&picked)
                .to_string();
            let text = String::from_utf8(bytes.clone()).ok();
            complete(
                &req.run,
                req.op_id,
                Ok(OpValue::JsonWithBytes(
                    serde_json::json!({ "name": name, "text": text }),
                    bytes,
                )),
            );
        }
        OpKind::FsExportFile { name, text, mime } => {
            let Some(app) = env.app.clone() else {
                complete(
                    &req.run,
                    req.op_id,
                    Err("exportFile needs the app UI — it is unavailable in headless runs".into()),
                );
                return;
            };
            // A string payload rides the JSON envelope; a byte payload
            // rides the side channel.
            let bytes = match &text {
                Some(t) => t.clone().into_bytes(),
                None => req._bytes.clone().unwrap_or_default(),
            };
            let result = export_file(&app, &export_name(&name), bytes, mime.as_deref()).await;
            complete(&req.run, req.op_id, result.map(OpValue::Json));
        }
        // ── tm:setup (onboarding runs only) ───────────────────────────
        OpKind::SetupParts => {
            let result = setup_env(&req.run)
                .map(|setup| OpValue::Json(Value::Array(
                    crate::package_import::list_parts(&setup.package_dir)
                        .into_iter()
                        .map(Value::String)
                        .collect(),
                )));
            complete(&req.run, req.op_id, result);
        }
        OpKind::SetupLoaded => {
            // `{ part, filter }` with `filter: null` for a whole part —
            // the record omits a missing filter, the script-facing shape
            // always names it (`p.filter === null` reads as intended).
            let result = setup_env(&req.run).map(|setup| {
                let loaded: Vec<Value> = setup
                    .loaded
                    .lock()
                    .iter()
                    .map(|p| serde_json::json!({ "part": p.part, "filter": p.filter }))
                    .collect();
                OpValue::Json(Value::Array(loaded))
            });
            complete(&req.run, req.op_id, result);
        }
        OpKind::SetupLoad { part, filter } => {
            let run = req.run.clone();
            let result =
                tauri::async_runtime::spawn_blocking(move || setup_load(&run, &part, filter.as_deref()))
                    .await
                    .map_err(|e| e.to_string())
                    .and_then(|r| r.map(OpValue::Json));
            complete(&req.run, req.op_id, result);
        }
        OpKind::SetupUnload { part, filter } => {
            let run = req.run.clone();
            let result =
                tauri::async_runtime::spawn_blocking(move || setup_unload(&run, &part, filter.as_deref()))
                    .await
                    .map_err(|e| e.to_string())
                    .and_then(|r| r.map(OpValue::Json));
            complete(&req.run, req.op_id, result);
        }
        OpKind::PromptList { path } => {
            let run = req.run.clone();
            let result = tauri::async_runtime::spawn_blocking(move || {
                let root = prompt_root(&run)?;
                // A framework that ships no prompts has no store yet: the
                // root listing is simply empty.
                let listed = match path.as_deref() {
                    None if !root.exists() => Vec::new(),
                    path => list_entry_values(&root, path)?,
                };
                Ok(OpValue::Json(Value::Array(listed)))
            })
            .await
            .map_err(|e| e.to_string())
            .and_then(|r| r);
            complete(&req.run, req.op_id, result);
        }
        OpKind::PromptRead { path } => {
            let run = req.run.clone();
            let result = tauri::async_runtime::spawn_blocking(move || {
                prompt_root(&run).and_then(|root| crate::bash::read_file_under(&root, &path))
            })
            .await
            .map_err(|e| e.to_string())
            .and_then(|r| r.map(|text| OpValue::Json(Value::String(text))));
            complete(&req.run, req.op_id, result);
        }
        OpKind::PromptWrite { path, contents } => {
            let run = req.run.clone();
            let result = tauri::async_runtime::spawn_blocking(move || {
                prompt_root(&run).and_then(|root| crate::bash::write_file_under(&root, &path, &contents))
            })
            .await
            .map_err(|e| e.to_string())
            .and_then(|r| r.map(|_| OpValue::Json(Value::Null)));
            complete(&req.run, req.op_id, result);
        }
        OpKind::PromptAppend { path, contents } => {
            let run = req.run.clone();
            let result = tauri::async_runtime::spawn_blocking(move || {
                prompt_root(&run).and_then(|root| append_under(&root, &path, &contents))
            })
            .await
            .map_err(|e| e.to_string())
            .and_then(|r| r.map(|_| OpValue::Json(Value::Null)));
            complete(&req.run, req.op_id, result);
        }
        OpKind::PromptEdit { path, old, new, all } => {
            let run = req.run.clone();
            let result = tauri::async_runtime::spawn_blocking(move || {
                prompt_root(&run)
                    .and_then(|root| crate::bash::edit_file_under(&root, &path, &old, &new, Some(all)))
                    .and_then(|edited| serde_json::to_value(edited).map_err(|e| e.to_string()))
            })
            .await
            .map_err(|e| e.to_string())
            .and_then(|r| r.map(OpValue::Json));
            complete(&req.run, req.op_id, result);
        }
        OpKind::PromptRemove { path } => {
            let run = req.run.clone();
            let result = tauri::async_runtime::spawn_blocking(move || {
                prompt_root(&run).and_then(|root| remove_under(&root, &path))
            })
            .await
            .map_err(|e| e.to_string())
            .and_then(|r| r.map(|_| OpValue::Json(Value::Null)));
            complete(&req.run, req.op_id, result);
        }
        // ── tm:agent ────────────────────────────────────────────────────
        OpKind::AgentWake { message } => {
            let result = crate::schedule::wake_agent(&message);
            complete(&req.run, req.op_id, result.map(|_| OpValue::Json(Value::Null)));
        }
        OpKind::AgentDecide { req: decision_req } => {
            let data_dir = env.data_dir.clone();
            let result = crate::agent::decide::decide(&data_dir, decision_req).await;
            complete(&req.run, req.op_id, result.map(OpValue::Json));
        }
    }
}

// ============================================================================
// Sandbox jail + app-managed carve-outs (§3.3)
// ============================================================================

/// Resolve a `tm:fs`/`tm:db` path under the sandbox root
/// (`bash::resolve_under` — traversal escapes are op errors). Returns the
/// absolute path plus the normalized forward-slash sandbox-relative path
/// (the string the carve-out checks and `list`'s output use; `""` is the
/// root).
fn jail(agent_dir: &Path, rel: &str) -> Result<(PathBuf, String), String> {
    let abs = crate::bash::resolve_under(agent_dir, rel)?;
    let stripped = abs.strip_prefix(agent_dir).unwrap_or(&abs);
    let norm = stripped.to_string_lossy().replace('\\', "/");
    Ok((abs, norm))
}

/// App-managed paths (§3.3, enforced not advised): the activity log —
/// `activity.db` plus its journal sidecars — and everything under
/// `docs/internal/` are app-owned and must survive arbitrary bodies.
/// Mutating `tm:fs` ops refuse them; reads stay open (a raw byte read of
/// a live DB can observe a mid-commit image — harmless to the DB itself).
fn ensure_writable_rel(rel: &str) -> Result<(), String> {
    if rel == "activity.db" || rel.starts_with("activity.db-") {
        return Err(format!(
            "`{rel}` is app-managed (the activity log) — read-only to bodies; query it via a readonly tm:db open"
        ));
    }
    if rel == "docs/internal" || rel.starts_with("docs/internal/") {
        return Err(format!(
            "`{rel}` is app-managed documentation — read-only to bodies"
        ));
    }
    Ok(())
}

/// Jail + carve-out + write (parent dirs created, mirroring the bash
/// sandbox's `write_file_under`).
fn write_jailed(agent_dir: &Path, rel: &str, bytes: &[u8]) -> Result<(), String> {
    let (abs, rel) = jail(agent_dir, rel)?;
    ensure_writable_rel(&rel)?;
    if let Some(parent) = abs.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("mkdir: {e}"))?;
    }
    std::fs::write(&abs, bytes).map_err(|e| format!("write `{rel}`: {e}"))
}

/// Recursive directory copy (removal is recursive by design; copy
/// matches so a duplicated tree is a real duplicate).
fn copy_dir(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir(&entry.path(), &target)?;
        } else {
            std::fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
}

/// `log`'s detail stringification: strings pass through, anything else
/// serializes to JSON (the old runtime's rule).
fn json_detail_string(v: Value) -> String {
    match v {
        Value::String(s) => s,
        other => other.to_string(),
    }
}

/// A directory listing in `tm:fs`'s `FileEntry` shape — `{ path, kind,
/// bytes, modified }`, `path` relative to `root`, sorted by path. Shared
/// by `tm:fs.list` (the sandbox) and `tm:setup.listPrompts` (the prompt
/// store), so the two read alike. `path` absent = the root.
fn list_entry_values(root: &Path, path: Option<&str>) -> Result<Vec<Value>, String> {
    let (abs, rel) = match path {
        Some(p) => jail(root, p)?,
        None => (root.to_path_buf(), String::new()),
    };
    if !abs.exists() {
        return Err(format!("list `{rel}`: no such directory"));
    }
    let mut entries = Vec::new();
    let rd = std::fs::read_dir(&abs).map_err(|e| format!("list `{rel}`: {e}"))?;
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let child_rel = if rel.is_empty() { name } else { format!("{rel}/{name}") };
        let meta = match entry.metadata() {
            Ok(m) => m,
            Err(_) => continue,
        };
        let kind = if meta.is_dir() { "dir" } else { "file" };
        let modified = meta.modified().ok().map(|t| {
            let dt: chrono::DateTime<chrono::Utc> = t.into();
            dt.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
        });
        entries.push(serde_json::json!({
            "path": child_rel,
            "kind": kind,
            "bytes": meta.len(),
            "modified": modified.map(Value::String).unwrap_or(Value::Null),
        }));
    }
    entries.sort_by(|a, b| a["path"].as_str().cmp(&b["path"].as_str()));
    Ok(entries)
}

// ============================================================================
// tm:fs — user-file exchange (the app's import/export dialogs)
// ============================================================================

/// The file name an export goes out under: the last path segment of
/// what the script named (the Android Downloads path is built from it),
/// never empty.
fn export_name(name: &str) -> String {
    let base = name
        .rsplit(['/', '\\'])
        .find(|s| !s.is_empty())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("export");
    base.chars()
        .map(|c| {
            if c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*') {
                '_'
            } else {
                c
            }
        })
        .collect()
}

/// `tm:fs.exportFile(name, contents)`: hand a file to the user. Desktop —
/// a save dialog, then a plain write (a cancelled dialog is an error, not
/// a silent no-op, so the script never mistakes it for success). Android —
/// the shared export path writes to `Downloads/train-me/` and fires the
/// system share sheet (`persist_export_artifact`); resolves with its
/// warning note, or `null`.
async fn export_file(
    app: &tauri::AppHandle,
    name: &str,
    bytes: Vec<u8>,
    mime: Option<&str>,
) -> Result<Value, String> {
    #[cfg(target_os = "android")]
    {
        let mime = mime.unwrap_or_else(|| "application/octet-stream");
        let note = crate::persist_export_artifact(app, None, &bytes, name, mime).await?;
        Ok(note.map(Value::String).unwrap_or(Value::Null))
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = mime;
        let dialog_app = app.clone();
        let dialog_name = name.to_string();
        let picked = tauri::async_runtime::spawn_blocking(move || -> Result<Option<String>, String> {
            use tauri_plugin_dialog::DialogExt;
            let picked = dialog_app
                .dialog()
                .file()
                .set_file_name(&dialog_name)
                .blocking_save_file();
            Ok(picked.map(|p| crate::package_import::file_path_to_string(&p)))
        })
        .await
        .map_err(|e| e.to_string())
        .and_then(|r| r)?;
        let Some(out) = picked else {
            return Err("export cancelled".into());
        };
        std::fs::write(&out, bytes).map_err(|e| format!("write `{out}`: {e}"))?;
        Ok(Value::Null)
    }
}

// ============================================================================
// tm:setup — the onboarding script's install access
// ============================================================================

/// The run's `tm:setup` backing. Every `tm:setup` op starts here, so a
/// body in any other run kind gets one clear error instead of a half-open
/// surface: the module is the onboarding script's alone.
fn setup_env(run: &Arc<RunShared>) -> Result<Arc<SetupEnv>, String> {
    run.setup.clone().ok_or_else(|| {
        "`tm:setup` is only available to the framework's onboarding script (onboarding.js)"
            .to_string()
    })
}

/// The prompt store root (`<data_dir>/prompts`) for a `*Prompt` op.
fn prompt_root(run: &Arc<RunShared>) -> Result<PathBuf, String> {
    setup_env(run).map(|setup| setup.prompts_root.clone())
}

/// Append to a text file under `root` (parents created).
fn append_under(root: &Path, rel: &str, contents: &str) -> Result<(), String> {
    use std::io::Write;
    let p = crate::bash::resolve_under(root, rel)?;
    if let Some(parent) = p.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
    }
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&p)
        .map_err(|e| format!("append `{rel}`: {e}"))?;
    f.write_all(contents.as_bytes())
        .map_err(|e| format!("append `{rel}`: {e}"))
}

/// Remove a file or directory under `root` (errors when it is missing).
fn remove_under(root: &Path, rel: &str) -> Result<(), String> {
    let p = crate::bash::resolve_under(root, rel)?;
    if !p.exists() {
        return Err(format!("remove `{rel}`: no such file or directory"));
    }
    let result = if p.is_dir() {
        std::fs::remove_dir_all(&p)
    } else {
        std::fs::remove_file(&p)
    };
    result.map_err(|e| format!("remove `{rel}`: {e}"))
}

/// Resolve a part argument for a setup op, refusing names that cannot be
/// loaded and naming what is available instead.
fn setup_part_dir(setup: &SetupEnv, op: &str, part: &str) -> Result<PathBuf, String> {
    let part = part.trim();
    if !crate::package_import::is_part_name(part) {
        return Err(format!(
            "{op}: `{part}` is not a part — name a top-level folder of the framework besides `base`"
        ));
    }
    if !setup.package_dir.join("base").is_dir() {
        return Err(format!(
            "{op}: the framework's package is no longer available, so its parts cannot be read — \
             reinstall the framework to run its setup"
        ));
    }
    let dir = setup.package_dir.join(part);
    if !dir.is_dir() {
        let available = crate::package_import::list_parts(&setup.package_dir);
        let list = if available.is_empty() {
            "none".to_string()
        } else {
            available.join(", ")
        };
        return Err(format!(
            "{op}: part `{part}` does not exist in the framework (available: {list})"
        ));
    }
    Ok(dir)
}

/// `part` or `part (filter `…`)` — how logs and errors name a loaded part.
fn describe_parts(parts: &[LoadedPart]) -> String {
    parts
        .iter()
        .map(|p| match &p.filter {
            Some(f) => format!("{} (`{f}`)", p.part),
            None => p.part.clone(),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// `tm:setup.load(part, filter?)`: merge a part of the kept package into
/// the live install — the install merge, narrowed to the files `filter`
/// selects — and record it on the installed-framework record so an update
/// re-applies it. Idempotent: a part already loaded as asked is copied
/// again (self-healing) and recorded once. A whole-part load supersedes
/// the part's earlier filtered loads. The whole op holds the
/// loaded-parts lock, so concurrent `load`/`unload` calls serialize
/// instead of racing on the record file.
fn setup_load(run: &Arc<RunShared>, part: &str, filter: Option<&str>) -> Result<Value, String> {
    let setup = setup_env(run)?;
    setup_part_dir(&setup, "load", part)?;
    let entry = LoadedPart {
        part: part.trim().to_string(),
        filter: crate::package_import::normalize_filter(filter),
    };
    crate::package_import::compile_filter(entry.filter.as_deref())
        .map_err(|e| format!("load: filter {e}"))?;

    let preserve = crate::package_manifest::GlobSet::new(&setup.preserve);
    let mut loaded = setup.loaded.lock();
    let merged = crate::package_import::merge_part(
        &setup.package_dir,
        &entry,
        &setup.prompts_root,
        &run.agent_dir,
        &preserve,
    )
    .map_err(|e| format!("load `{}`: {e}", entry.part))?;

    // The whole part covers every filtered load of it.
    if entry.filter.is_none() {
        loaded.retain(|p| p.part != entry.part || p.filter.is_none());
    }
    if !loaded.contains(&entry) {
        loaded.push(entry.clone());
        record_loaded_parts(&setup.data_dir, &loaded);
    }
    crate::schedule::log_activity(
        &run.agent_dir,
        "onboarding",
        "load",
        &format!(
            "{}: {} prompt file(s), {} agent file(s)",
            describe_parts(std::slice::from_ref(&entry)),
            merged.prompts,
            merged.agent_files
        ),
    );
    serde_json::to_value(&merged).map_err(|e| e.to_string())
}

/// `tm:setup.unload(part, filter?)`: take what `load` put down back out.
/// Every entry for the part (or just the one with that filter) leaves the
/// selection; the files it provided are deleted — or restored from the
/// provider still shipping them: base, or a part loaded later.
/// Unloading a part that is not loaded is an error, not a no-op: it
/// names a part the script never loaded, and a typo would otherwise pass
/// silently.
fn setup_unload(run: &Arc<RunShared>, part: &str, filter: Option<&str>) -> Result<Value, String> {
    let setup = setup_env(run)?;
    let part = part.trim();
    if !crate::package_import::is_part_name(part) {
        return Err(format!(
            "unload: `{part}` is not a part — name a top-level folder of the framework besides `base`"
        ));
    }
    let filter = crate::package_import::normalize_filter(filter);
    crate::package_import::compile_filter(filter.as_deref())
        .map_err(|e| format!("unload: filter {e}"))?;

    let preserve = crate::package_manifest::GlobSet::new(&setup.preserve);
    let mut loaded = setup.loaded.lock();
    let (removed, remaining): (Vec<LoadedPart>, Vec<LoadedPart>) = loaded
        .iter()
        .cloned()
        .partition(|p| {
            p.part == part && filter.as_ref().map_or(true, |f| p.filter.as_ref() == Some(f))
        });
    if removed.is_empty() {
        let current = describe_parts(&loaded);
        let list = if current.is_empty() {
            "nothing is".to_string()
        } else {
            format!("loaded: {current}")
        };
        let asked = describe_parts(&[LoadedPart {
            part: part.to_string(),
            filter: filter.clone(),
        }]);
        return Err(format!("unload: {asked} is not loaded ({list})"));
    }
    let unmerged = crate::package_import::unmerge_part(
        &setup.package_dir,
        &removed,
        &remaining,
        &setup.prompts_root,
        &run.agent_dir,
        &preserve,
    )
    .map_err(|e| format!("unload `{part}`: {e}"))?;
    *loaded = remaining;
    record_loaded_parts(&setup.data_dir, &loaded);
    crate::schedule::log_activity(
        &run.agent_dir,
        "onboarding",
        "unload",
        &format!(
            "{}: {} prompt file(s), {} agent file(s) removed",
            describe_parts(&removed),
            unmerged.prompts,
            unmerged.agent_files
        ),
    );
    Ok(serde_json::json!({
        "prompts": unmerged.prompts,
        "agentFiles": unmerged.agent_files,
    }))
}

/// Persist the installed selection on the installed-framework record
/// (`framework.json`). A missing record is logged and otherwise ignored —
/// the files are already in place; only update re-application is lost.
fn record_loaded_parts(data_dir: &Path, loaded: &[LoadedPart]) {
    match crate::package_manifest::read_installed_framework(data_dir) {
        Some(mut record) => {
            record.parts = loaded.to_vec();
            if let Err(e) = crate::package_manifest::write_installed_framework(data_dir, &record) {
                log::warn!("[tm:setup] could not record loaded parts: {e}");
            }
        }
        None => log::warn!("[tm:setup] no installed-framework record — loaded parts not recorded"),
    }
}

// ============================================================================
// tm:db — rusqlite, one engine per file, DELETE journal pinned (§3.3)
// ============================================================================

/// Per-run `tm:db` connection pool, dispatcher-side: run_id → handle →
/// Connection. Pool lifetime is tied to the RUN, not to `close()` — a
/// body that never calls `close` must not leak DELETE-mode connections
/// past the run (§3.3).
static DB_POOLS: std::sync::OnceLock<parking_lot::Mutex<HashMap<String, RunDbPool>>> =
    std::sync::OnceLock::new();

/// One run's pooled connections, tagged with the generation of the run
/// context that opened them. A replaced run (same `run_id`, new
/// generation) must never see — or be seen by — the old pool (§3.3).
struct RunDbPool {
    gen: u64,
    conns: HashMap<String, std::sync::Arc<parking_lot::Mutex<rusqlite::Connection>>>,
}

fn db_pools() -> &'static parking_lot::Mutex<HashMap<String, RunDbPool>> {
    DB_POOLS.get_or_init(|| parking_lot::Mutex::new(HashMap::new()))
}

/// Close every connection the run opened. Called from BOTH run-end
/// paths: the worker thread's exit closure (natural settle and consumed
/// teardown — `js/mod.rs`) and directly inside `give_up_blocking` (a
/// worker parked in a synchronous loop never consumes `Teardown`, so
/// routing cleanup through the worker alone would leak connections
/// exactly when the run misbehaved most, §3.3).
/// Generation-scoped: a replaced run's exit leaves the replacement's
/// pool alone.
pub fn drop_run_dbs(run_id: &str, gen: u64) {
    let mut pools = db_pools().lock();
    if pools.get(run_id).is_some_and(|p| p.gen == gen) {
        pools.remove(run_id);
    }
}

#[cfg(test)]
pub(crate) fn db_pool_has_run(run_id: &str) -> bool {
    db_pools().lock().contains_key(run_id)
}

/// Open a sandbox-jailed SQLite connection with the §3.3 rules applied:
/// any open under `docs/internal/` refuses; non-readonly opens of
/// `activity.db` refuse; writable opens pin `journal_mode = DELETE` (the
/// bash `sqlite` builtin is Turso and snapshots only the main file — a
/// WAL sidecar would lose committed transactions across a snapshot
/// round-trip; DELETE is the on-disk contract both engines agree on).
fn open_jailed_db(
    agent_dir: &Path,
    path: &str,
    readonly: bool,
) -> Result<rusqlite::Connection, String> {
    let (abs, rel) = jail(agent_dir, path)?;
    if rel == "docs/internal" || rel.starts_with("docs/internal/") {
        return Err(format!(
            "tm:db: `{rel}` is app-managed documentation — databases may not live there"
        ));
    }
    if (rel == "activity.db" || rel.starts_with("activity.db-")) && !readonly {
        return Err(
            "`activity.db` is app-managed (the activity log) — open it readonly".into(),
        );
    }
    if !readonly {
        ensure_writable_rel(&rel)?;
    }
    let conn = if readonly {
        rusqlite::Connection::open_with_flags(
            &abs,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
    } else {
        if let Some(parent) = abs.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("mkdir: {e}"))?;
        }
        rusqlite::Connection::open(&abs)
    }
    .map_err(|e| format!("open `{rel}`: {e}"))?;
    conn.busy_timeout(std::time::Duration::from_secs(3))
        .map_err(|e| format!("open `{rel}`: {e}"))?;
    if !readonly {
        let mode: String = conn
            .query_row("PRAGMA journal_mode = DELETE", [], |row| row.get(0))
            .map_err(|e| format!("`{rel}`: journal pin failed: {e}"))?;
        if !mode.eq_ignore_ascii_case("delete") {
            return Err(format!("`{rel}`: journal_mode is `{mode}` — could not pin DELETE"));
        }
    }
    Ok(conn)
}

/// Shared body of `DbQuery`/`DbExec`: take the connection out of the run
/// pool (exclusive use for the op's duration), run the statement on a
/// blocking thread, then hand it back — unless the run ended while the
/// query was in flight (`drop_run_dbs` removed the run's map), in which
/// case the connection drops here: no connection outlives the run by
/// more than one op (§3.3).
async fn db_query_op(
    run: &Arc<RunShared>,
    op_id: u64,
    handle: String,
    sql: String,
    params: Vec<Value>,
    exec: bool,
) {
    let run_id = run.run_id.clone();
    // Clone the shared handle and leave it in the pool: concurrent ops
    // on one handle serialize on the connection's mutex — the documented
    // "share one Database handle" concurrency model — instead of
    // reporting a spurious `is closed`. When the run ends, drop_run_dbs
    // removes the run's map and the in-flight Arc becomes the last
    // owner, so no connection outlives the run by more than one op
    // (§3.3, same property the take-out protocol had).
    let Some(conn) = db_pools()
        .lock()
        .get(&run_id)
        .filter(|pool| pool.gen == run.gen)
        .and_then(|pool| pool.conns.get(&handle).cloned())
    else {
        return complete(
            run,
            op_id,
            Err(format!("database handle `{handle}` is closed")),
        );
    };
    let sql_params: Vec<rusqlite::types::Value> =
        match params.iter().map(json_to_sql).collect::<Result<Vec<_>, _>>() {
            Ok(v) => v,
            Err(e) => return complete(run, op_id, Err(e)),
        };
    let joined = tauri::async_runtime::spawn_blocking(move || {
        let conn = conn.lock();
        if exec {
            db_exec(&conn, &sql, &sql_params)
        } else {
            db_query(&conn, &sql, &sql_params)
        }
    })
    .await;
    let out = match joined {
        Ok(out) => out,
        Err(e) => return complete(run, op_id, Err(e.to_string())),
    };
    complete(run, op_id, out.map(OpValue::Json));
}

fn db_query(
    conn: &rusqlite::Connection,
    sql: &str,
    params: &[rusqlite::types::Value],
) -> Result<Value, String> {
    let mut stmt = conn.prepare(sql).map_err(|e| format!("prepare: {e}"))?;
    let names: Vec<String> = stmt
        .column_names()
        .iter()
        .map(|s| s.to_string())
        .collect();
    let mut rows = stmt
        .query(rusqlite::params_from_iter(params.iter()))
        .map_err(|e| format!("query: {e}"))?;
    let mut out = Vec::new();
    while let Some(row) = rows.next().map_err(|e| format!("query: {e}"))? {
        let mut record = serde_json::Map::new();
        for (i, name) in names.iter().enumerate() {
            let value = row
                .get_ref(i)
                .map_err(|e| format!("query: {e}"))?;
            record.insert(name.clone(), sql_to_json(value)?);
        }
        out.push(Value::Object(record));
    }
    Ok(Value::Array(out))
}

fn db_exec(
    conn: &rusqlite::Connection,
    sql: &str,
    params: &[rusqlite::types::Value],
) -> Result<Value, String> {
    let changes = conn
        .execute(sql, rusqlite::params_from_iter(params.iter()))
        .map_err(|e| format!("exec: {e}"))?;
    Ok(serde_json::json!({ "changes": changes }))
}

/// JSON op params → rusqlite values. Scalars only — a row's columns are
/// scalars, and an object/array param is a caller bug worth a loud error.
fn json_to_sql(v: &Value) -> Result<rusqlite::types::Value, String> {
    use rusqlite::types::Value as Sql;
    match v {
        Value::Null => Ok(Sql::Null),
        Value::Bool(b) => Ok(Sql::Integer(*b as i64)),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(Sql::Integer(i))
            } else if let Some(f) = n.as_f64() {
                Ok(Sql::Real(f))
            } else {
                Err("params: number out of range".into())
            }
        }
        Value::String(s) => Ok(Sql::Text(s.clone())),
        other => Err(format!("params must be scalars (got {other})")),
    }
}

fn sql_to_json(v: rusqlite::types::ValueRef<'_>) -> Result<Value, String> {
    use rusqlite::types::ValueRef;
    Ok(match v {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(i) => serde_json::json!(i),
        ValueRef::Real(f) => serde_json::Number::from_f64(f)
            .map(Value::Number)
            .unwrap_or(Value::Null),
        ValueRef::Text(t) => Value::String(String::from_utf8_lossy(t).into_owned()),
        ValueRef::Blob(b) => Value::Array(b.iter().map(|x| serde_json::json!(x)).collect()),
    })
}

// ============================================================================
// tm:data — engine-curated reads (the DB schema stays private, §3.1)
// ============================================================================

fn engine_db(path: PathBuf) -> Result<rusqlite::Connection, String> {
    let conn = rusqlite::Connection::open(path).map_err(|e| e.to_string())?;
    conn.busy_timeout(std::time::Duration::from_secs(3))
        .map_err(|e| e.to_string())?;
    Ok(conn)
}

/// RFC 3339 timestamp → local day (`%Y-%m-%d`), the engine's day key.
fn local_day_of(ts: &str) -> Option<String> {
    crate::economy::parse_ts(ts).map(|d| {
        d.with_timezone(&chrono::Local)
            .date_naive()
            .format("%Y-%m-%d")
            .to_string()
    })
}

/// `points(days?)` — balance plus a per-local-day delta/balance series
/// (balance at each day's END), oldest first, last `days` days
/// (default 30).
fn data_points(state_dir: &Path, days: Option<f64>) -> Result<Value, String> {
    let econ = engine_db(state_dir.join("economy.db"))?;
    let balance = crate::economy::balance(&econ)?;
    let days = days.unwrap_or(30.0).clamp(1.0, 365.0) as usize;
    let mut stmt = econ
        .prepare("SELECT ts, delta FROM ledger ORDER BY id ASC")
        .map_err(|e| e.to_string())?;
    let rows: Vec<(String, i64)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .map_err(|e| e.to_string())?
        .filter_map(Result::ok)
        .collect();
    let mut series: Vec<(String, i64, i64)> = Vec::new();
    for (ts, delta) in rows {
        let Some(day) = local_day_of(&ts) else { continue };
        match series.last_mut() {
            Some((d, sum, bal)) if *d == day => {
                *sum += delta;
                *bal += delta;
            }
            _ => {
                // A new day starts from the running balance, not from zero
                // — `balance` is the balance at that day's END.
                let prev = series.last().map(|(_, _, b)| *b).unwrap_or(0);
                series.push((day, delta, prev + delta));
            }
        }
    }
    let out: Vec<Value> = series
        .iter()
        .rev()
        .take(days)
        .rev()
        .map(|(day, delta, bal)| serde_json::json!({ "day": day, "delta": delta, "balance": bal }))
        .collect();
    Ok(serde_json::json!({ "balance": balance, "series": out }))
}

/// `occurrences(container, { limit })` — newest-first `{ day, status }`
/// history for one routine, day = local day of resolution (or start /
/// creation for runs that never resolved). Default limit 90.
fn data_occurrences(state_dir: &Path, container: &str, limit: Option<f64>) -> Result<Value, String> {
    let sched = engine_db(state_dir.join("schedule.db"))?;
    let limit = limit.unwrap_or(90.0).clamp(1.0, 1000.0) as i64;
    let mut stmt = sched
        .prepare(
            "SELECT COALESCE(resolved, started, created) AS at, status FROM occurrences \
             WHERE container = ?1 ORDER BY at DESC LIMIT ?2",
        )
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(rusqlite::params![container, limit], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })
        .map_err(|e| e.to_string())?;
    let out: Vec<Value> = rows
        .filter_map(Result::ok)
        .map(|(at, status)| {
            let day = local_day_of(&at).unwrap_or(at);
            serde_json::json!({ "day": day, "status": status })
        })
        .collect();
    Ok(Value::Array(out))
}

/// `goalProgress(template, { days })` — newest-first per-day progress for
/// one goal template: `{ day, count, target, unit, status }` rows, where
/// `count` is the day's total in the goal's unit (`count` occurrences or
/// minutes) and `status` is `open | success | failed | exempt`. Default
/// 30 days, capped at 365.
fn data_goal_progress(
    agent_dir: &Path,
    state_dir: &Path,
    template: &str,
    days: Option<f64>,
) -> Result<Value, String> {
    let sched = engine_db(state_dir.join("schedule.db"))?;
    // Same js→ts resolution as the engine's reconcile: the returned rel
    // is exactly the goal_days template key.
    let (rel, full) = crate::schedule::resolve_template(agent_dir, template)?;
    let content = std::fs::read_to_string(&full).map_err(|e| format!("`{rel}`: {e}"))?;
    let (task, _) = crate::format::parse_task(&content);
    let goal = task
        .and_then(|t| t.goal)
        .ok_or_else(|| format!("`{rel}` sets no `goal`"))?;
    let days = days.unwrap_or(30.0).clamp(1.0, 365.0) as i64;
    let target = goal.target();
    let unit = if goal.is_time() { "minutes" } else { "count" };
    let mut stmt = sched
        .prepare(
            "SELECT day, count, status FROM goal_days \
             WHERE template = ?1 ORDER BY day DESC LIMIT ?2",
        )
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(rusqlite::params![rel, days], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?))
        })
        .map_err(|e| e.to_string())?;
    let out: Vec<Value> = rows
        .filter_map(Result::ok)
        .map(|(day, count, status)| {
            serde_json::json!({ "day": day, "count": count, "target": target, "unit": unit, "status": status })
        })
        .collect();
    Ok(Value::Array(out))
}

/// `chastity()` — lock state only; the hidden code never crosses to
/// bodies (§9.2).
fn data_chastity(state_dir: &Path) -> Value {
    let st = crate::chastity::ChastityState::load(&state_dir.join("chastity.json"));
    serde_json::json!({ "locked": st.locked, "lockedAt": st.locked_at })
}

/// `today()` — the engine's v2 summary shape, curated: the local day,
/// the balance, today's routine timeline, the goal day-cards, and the
/// open task instances. Everything else the Today view shows (store,
/// ledger rows, pending queue) is engine-internal noise for a body.
fn data_today(agent_dir: &Path, state_dir: &Path) -> Result<Value, String> {
    let summary = crate::schedule::v2_summary_core(agent_dir, state_dir)?;
    let day = local_day_of(&crate::economy::now_ts()).unwrap_or_default();
    Ok(serde_json::json!({
        "day": day,
        "balance": summary.balance,
        "timeline": to_json_value(&summary.timeline)?,
        "goals": to_json_value(&summary.goals)?,
        "tasks": to_json_value(&summary.tasks)?,
    }))
}

fn to_json_value<T: serde::Serialize + ?Sized>(v: &T) -> Result<Value, String> {
    serde_json::to_value(v).map_err(|e| e.to_string())
}

fn complete(run: &Arc<RunShared>, op_id: u64, result: Result<OpValue, String>) {
    send_worker(run, WorkerMsg::OpCompleted { op_id, result });
}

fn send_worker(run: &Arc<RunShared>, msg: WorkerMsg) {
    if run.torn_down.load(Ordering::Relaxed) {
        // Give-up cleared the completion route — teardown wins; pending
        // promises are dropped with the context.
        return;
    }
    let _ = run.worker_tx.send(msg);
}

// ============================================================================
// Debug-time-aware sliced sleep (the `wait` core)
// ============================================================================

/// Sleep until `debug_time::now() + secs`, re-reading the shifted clock
/// every slice so a debug time-machine skip fast-forwards the wait. In
/// release builds the offset is const-0 and this is a plain sleep.
pub async fn sliced_sleep(secs: f64) -> Result<OpValue, String> {
    let deadline = debug_now_secs() + secs;
    loop {
        let remaining = deadline - debug_now_secs();
        if remaining <= 0.0 {
            return Ok(OpValue::Json(Value::Null));
        }
        let slice = remaining.min(1.0).max(0.0);
        tokio::time::sleep(std::time::Duration::from_secs_f64(slice)).await;
    }
}

/// The engine clock in fractional seconds (wall clock + debug offset).
pub(crate) fn debug_now_secs() -> f64 {
    let now = crate::debug_time::now();
    now.timestamp() as f64 + now.timestamp_subsec_nanos() as f64 / 1e9
}

// ============================================================================
// Manifest pipeline (prepare/play, both modes)
// ============================================================================

/// Run the manifest pipeline for `src` (`manifest_status` →
/// `render_manifest` → `read_manifest` → import splicing). Renders only
/// when stale; the render reuses the app-wide engine lock and emits the
/// same progress events the `render_manifest` command does, so the
/// session chrome's progress pill (event-fed) covers script-triggered
/// renders too. Headless runs never render — they play prerendered
/// manifests on the nominal clock.
fn ensure_manifest(env: &RuntimeEnv, src: &str) -> Result<PreparedScript, String> {
    let agent_dir = &env.agent_dir;
    let tracks_dir = &env.tracks_dir;
    let script_abs = agent_dir.join(src);
    let script_bytes =
        std::fs::read(&script_abs).map_err(|e| format!("audio script `{src}`: {e}"))?;
    let track_dir = tracks_dir.join(crate::manifest::manifest_id(src));
    let manifest_path = track_dir.join("manifest.json");

    let fresh = std::fs::read_to_string(&manifest_path)
        .ok()
        .and_then(|raw| serde_json::from_str::<crate::manifest::Manifest>(&raw).ok())
        .map(|existing| {
            let script_dir = script_abs
                .parent()
                .unwrap_or_else(|| std::path::Path::new("."))
                .to_path_buf();
            let current_glob_digest = std::str::from_utf8(&script_bytes).ok().and_then(|source| {
                crate::audio_renderer::glob_digest(source, &script_dir, agent_dir)
            });
            let current_clips_digest = std::str::from_utf8(&script_bytes).ok().and_then(|source| {
                crate::audio_renderer::clips_digest(source, &script_dir, agent_dir)
            });
            existing.version == crate::manifest::MANIFEST_VERSION
                && existing.hash == crate::manifest::hash_bytes(&script_bytes)
                && existing.glob_digest == current_glob_digest
                && existing.clips_digest == current_clips_digest
                && crate::audio_renderer::has_any_wav(&track_dir)
        })
        .unwrap_or(false);

    if !fresh {
        // Leaked only when actually rendering — the progress callback
        // outlives this call and is the sole consumer. Fresh-manifest
        // playback (every `prepare`/`play` on an up-to-date script)
        // must not allocate, or stay-mounted screens that loop audio
        // leak a path string per call.
        let src_static: &'static str = Box::leak(src.to_string().into_boxed_str());
        if env.app.is_none() {
            // Headless with no webview/engine contract: prerendered
            // manifests still play (the nominal clock needs no audio);
            // anything else fails with a clear message.
            return Err(format!(
                "audio script `{src}` has no fresh render (headless run — no engine to render it)"
            ));
        }
        let mut guard = env.renderer.lock();
        if guard.is_none() {
            let checkpoint =
                crate::settings::AgentSettings::load(&env.data_dir.join("settings.json"))
                    .audio
                    .tts_checkpoint;
            let r = crate::audio_renderer::AudioRenderer::new(&env.model_dir, &checkpoint)
                .map_err(|e| format!("engine init failed: {e:#}"))?;
            *guard = Some(r);
        }
        let renderer = guard.as_mut().expect("renderer just initialized");
        // Progress for script-triggered renders is EVENT-ONLY: a plain
        // `render-manifest-progress` emitter (same payload the command
        // and the prerender pass emit), so the app-wide render registry
        // and its progress pill cover these renders too. Deliberately
        // NOT `render_notify::make_tick_sink`: that sink reaches the
        // notification plugin's desktop backend, and linking it from
        // this call graph explodes the Windows test binary's imports
        // (STATUS_ENTRYPOINT_NOT_FOUND — the same constraint that keeps
        // schedule.rs's notify() event-only). The trade-off: no OS
        // notification for renders started by a script body.
        let tracker = env.app.clone().map(|app| {
            Arc::new(std::sync::Mutex::new(crate::progress::ProgressTracker {
                ledger: crate::progress::Ledger::new(),
                callback: Box::new(move |snap: &crate::progress::Snapshot| {
                    use tauri::Emitter;
                    let _ = app.emit(
                        "render-manifest-progress",
                        serde_json::json!({
                            "script": src_static,
                            "done": snap.done,
                            "total": snap.total,
                            "pct": snap.pct,
                            "label": snap.label,
                            "eta_secs": serde_json::Value::Null,
                        }),
                    );
                }),
            }))
        });
        renderer
            .render_manifest(src, agent_dir, tracks_dir, tracker.as_ref())
            .map_err(|e| format!("render `{src}` failed: {e:#}"))?;
        if let Some(app) = &env.app {
            use tauri::Emitter;
            let _ = app.emit(
                "render-manifest-done",
                serde_json::json!({ "script": src, "ok": true }),
            );
        }
    }

    // Read the manifest as JSON, resolve relative file paths, splice
    // imports, then deserialize the final tree for the nominal math.
    let raw = std::fs::read_to_string(&manifest_path)
        .map_err(|e| format!("read manifest `{src}`: {e}"))?;
    let mut value: Value =
        serde_json::from_str(&raw).map_err(|e| format!("parse manifest `{src}`: {e}"))?;
    crate::manifest::resolve_paths_recursive(&mut value["root"], &track_dir);
    let spliced = splice_imports(value["root"].take(), &mut Vec::new())
        .map_err(|e| format!("`{src}`: {e}"))?;
    PreparedScript::from_json(src.to_string(), spliced)
        .map_err(|e| format!("decode manifest tree `{src}`: {e}"))
}

/// Splice `<import>` manifests into a static tree (port of the webview's
/// `resolveImports`). `stack` guards against circular includes (diamond
/// includes resolve twice).
fn splice_imports(seg: Value, stack: &mut Vec<String>) -> Result<Value, String> {
    let Value::Object(map) = seg else {
        return Ok(seg);
    };
    match map.get("type").and_then(Value::as_str) {
        Some("import") => {
            let manifest = map
                .get("manifest")
                .and_then(Value::as_str)
                .ok_or("import node without a manifest path")?
                .to_string();
            if stack.contains(&manifest) {
                return Err(format!("circular <include>: {manifest}"));
            }
            let raw = std::fs::read_to_string(&manifest)
                .map_err(|e| format!("read included manifest {manifest}: {e}"))?;
            let mut inner: Value = serde_json::from_str(&raw)
                .map_err(|e| format!("parse included manifest {manifest}: {e}"))?;
            let base = std::path::Path::new(&manifest)
                .parent()
                .unwrap_or_else(|| std::path::Path::new("."))
                .to_path_buf();
            crate::manifest::resolve_paths_recursive(&mut inner["root"], &base);
            stack.push(manifest);
            let spliced = splice_imports(inner["root"].take(), stack);
            stack.pop();
            spliced
        }
        Some("sequence") => map_children(map, "children", stack),
        Some("random") | Some("scramble") => map_children(map, "options", stack),
        Some("loop") => map_child(map, "child", stack),
        Some("background") => map_child(map, "layer", stack),
        Some("zone") => map_child(map, "child", stack),
        Some("overlay") => {
            let mut out = map.clone();
            let Some(Value::Array(parts)) = map.get("parts").cloned() else {
                return Ok(Value::Object(out));
            };
            let mut new_parts = Vec::with_capacity(parts.len());
            for part in parts {
                let mut p = part;
                if let Some(seg) = p.get("segment").cloned() {
                    p["segment"] = splice_imports(seg, stack)?;
                }
                new_parts.push(p);
            }
            out.insert("parts".into(), Value::Array(new_parts));
            Ok(Value::Object(out))
        }
        _ => Ok(Value::Object(map)),
    }
}

fn map_children(
    map: serde_json::Map<String, Value>,
    key: &str,
    stack: &mut Vec<String>,
) -> Result<Value, String> {
    let mut out = map;
    if let Some(Value::Array(children)) = out.get(key).cloned() {
        let mut new_children = Vec::with_capacity(children.len());
        for c in children {
            new_children.push(splice_imports(c, stack)?);
        }
        out.insert(key.into(), Value::Array(new_children));
    }
    Ok(Value::Object(out))
}

fn map_child(
    mut map: serde_json::Map<String, Value>,
    key: &str,
    stack: &mut Vec<String>,
) -> Result<Value, String> {
    if let Some(child) = map.get(key).cloned() {
        map.insert(key.into(), splice_imports(child, stack)?);
    }
    Ok(Value::Object(map))
}

// ============================================================================
// Headless nominal audio clock
// ============================================================================

struct NominalClock {
    /// Position at `anchor` (nominal seconds).
    base: f64,
    /// Engine-clock seconds when `base` was set.
    anchor: f64,
    rate: f64,
    playing: bool,
    /// None = unbounded (a loopZone without `n`).
    end: Option<f64>,
    /// Loop window: (start, span) — when position reaches start + span it
    /// rewinds to start.
    loop_window: Option<(f64, f64)>,
    /// Rewinds still owed on the loop window (loopZone with `n`: the
    /// extra passes after the current one). `u32::MAX` for an unbounded
    /// loop (no `n`).
    loop_passes_left: u32,
    /// Node offsets still ahead of the playhead, ascending.
    pending: Vec<(f64, String)>,
    /// Nodes inside the loop window, re-seeded each iteration.
    loop_nodes: Vec<(f64, String)>,
}

impl NominalClock {
    fn position(&self) -> f64 {
        if self.playing {
            self.base + (debug_now_secs() - self.anchor) * self.rate
        } else {
            self.base
        }
    }

    fn rebase(&mut self, position: f64) {
        self.base = position;
        self.anchor = debug_now_secs();
    }
}

static NOMINAL_CLOCKS: std::sync::OnceLock<
    parking_lot::Mutex<HashMap<String, Arc<parking_lot::Mutex<NominalClock>>>>,
> = std::sync::OnceLock::new();

fn nominal_clocks(
) -> &'static parking_lot::Mutex<HashMap<String, Arc<parking_lot::Mutex<NominalClock>>>> {
    NOMINAL_CLOCKS.get_or_init(|| parking_lot::Mutex::new(HashMap::new()))
}

/// Drive one headless handle's nominal timeline: position reports (~4 Hz),
/// node crossings, and the end deadline, all on the debug-time-aware
/// clock. Silent by definition. The handle key is `<run_id>:<handle>`.
fn spawn_nominal_driver(
    run: Arc<RunShared>,
    handle: String,
    prepared: PreparedScript,
) {
    // Every zone/mark offset, ascending (first `random` option only —
    // the same static approximation the nominal math makes).
    let mut offsets: Vec<(f64, String)> = Vec::new();
    collect_offsets(&prepared.root, 0.0, &mut offsets);
    offsets.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));

    let end = prepared.duration.is_finite().then_some(prepared.duration);
    let clock = Arc::new(parking_lot::Mutex::new(NominalClock {
        base: 0.0,
        anchor: debug_now_secs(),
        rate: 1.0,
        playing: true,
        end,
        loop_window: None,
        loop_passes_left: 0,
        pending: offsets,
        loop_nodes: Vec::new(),
    }));
    let key = nominal_key(&run.run_id, &handle);
    nominal_clocks().lock().insert(key.clone(), clock.clone());

    tauri::async_runtime::spawn(async move {
        let mut last_report = f64::MIN;
        loop {
            if run.torn_down.load(Ordering::Relaxed) {
                break;
            }
            let (position, ended, crossed) = {
                let mut c = clock.lock();
                // Loop rewinds (loopZone): position folds back into the
                // window and the window's nodes re-arm, once per owed
                // pass — when the passes run out the window drops and
                // the clock continues past the zone to the
                // (pass-extended) end.
                if let Some((start, span)) = c.loop_window {
                    let p = c.position();
                    if p >= start + span {
                        if c.loop_passes_left > 0 {
                            c.loop_passes_left -= 1;
                            c.rebase(start + ((p - start) % span));
                            c.pending = c.loop_nodes.clone();
                        } else {
                            c.loop_window = None;
                        }
                    }
                }
                let position = c.position();
                let mut crossed = Vec::new();
                while let Some((offset, _)) = c.pending.first() {
                    if position >= *offset {
                        let (_, name) = c.pending.remove(0);
                        crossed.push(name);
                    } else {
                        break;
                    }
                }
                let ended = c.end.is_some_and(|e| position >= e);
                if ended {
                    c.playing = false;
                }
                (position, ended, crossed)
            };
            for name in crossed {
                send_worker(
                    &run,
                    WorkerMsg::AudioEvent {
                        handle: handle.clone(),
                        event: AudioEventKind::Node(name),
                        position: Some(position),
                    },
                );
            }
            if position - last_report >= 0.25 {
                last_report = position;
                send_worker(
                    &run,
                    WorkerMsg::AudioEvent {
                        handle: handle.clone(),
                        event: AudioEventKind::Position,
                        position: Some(position),
                    },
                );
            }
            if ended {
                send_worker(
                    &run,
                    WorkerMsg::AudioEvent {
                        handle: handle.clone(),
                        event: AudioEventKind::Ended,
                        position: Some(position),
                    },
                );
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        nominal_clocks().lock().remove(&key);
    });
}

/// Depth-first nominal offsets for every zone/mark under `seg`, matching
/// `nominal_offset_of`'s spine accumulation (alternatives and parallel
/// layers contribute nothing before the on-path child).
fn collect_offsets(seg: &crate::manifest::Segment, base: f64, out: &mut Vec<(f64, String)>) {
    use crate::manifest::Segment;
    match seg {
        Segment::Sequence { children } => {
            let mut acc = base;
            for child in children {
                collect_offsets(child, acc, out);
                acc += super::audio::segment_duration(child);
            }
        }
        // A `random` resolves statically to its first option (same
        // approximation as `segment_duration`).
        Segment::Random { options } => {
            if let Some(first) = options.first() {
                collect_offsets(first, base, out);
            }
        }
        Segment::Mark { name } => out.push((base, name.clone())),
        Segment::Zone { name, child } => {
            out.push((base, name.clone()));
            collect_offsets(child, base, out);
        }
        Segment::Loop { child, .. } => collect_offsets(child, base, out),
        Segment::Background { layer, .. } => collect_offsets(layer, base, out),
        Segment::Scramble { .. } | Segment::Static { .. } | Segment::Import { .. } => {}
        Segment::Overlay { .. } => {
            for child in super::audio::children_of(seg) {
                collect_offsets(child, base, out);
            }
        }
    }
}

fn nominal_key(run_id: &str, handle: &str) -> String {
    format!("{run_id}:{handle}")
}

/// Apply a control op to a headless nominal clock. Seek/loopZone offsets
/// arrive precomputed from the worker (it owns the tree).
fn nominal_ctl(
    run: &Arc<RunShared>,
    handle: &str,
    ctl: &AudioCtl,
    position_hint: Option<f64>,
    span: Option<f64>,
    n: Option<i64>,
    value: Option<f64>,
) {
    let key = nominal_key(&run.run_id, handle);
    let clocks = nominal_clocks().lock();
    let Some(clock) = clocks.get(&key) else {
        return;
    };
    let mut c = clock.lock();
    match ctl {
        AudioCtl::Pause => {
            let p = c.position();
            c.rebase(p);
            c.playing = false;
        }
        AudioCtl::Resume => {
            let p = c.position();
            c.rebase(p);
            c.playing = true;
        }
        AudioCtl::SetSpeed => {
            let p = c.position();
            c.rebase(p);
            if let Some(v) = value {
                c.rate = v.clamp(0.5, 1.5);
            }
        }
        AudioCtl::Seek => {
            if let Some(target) = position_hint {
                c.rebase(target);
                // Everything before the target is dropped by a seek —
                // those marks never fire.
                c.pending.retain(|(offset, _)| *offset >= target);
            }
        }
        AudioCtl::LoopZone => {
            if let (Some(start), Some(span)) = (position_hint, span) {
                c.rebase(start);
                c.loop_nodes = c
                    .pending
                    .iter()
                    .filter(|(offset, _)| *offset >= start && *offset < start + span)
                    .cloned()
                    .collect();
                c.pending.retain(|(offset, _)| *offset >= start);
                match n {
                    None => {
                        // Until stop/seek: loop forever, never reaches the
                        // original end.
                        c.loop_window = Some((start, span));
                        c.loop_passes_left = u32::MAX;
                        c.end = None;
                    }
                    Some(n) => {
                        // The current pass is #1; `n - 1` extra passes
                        // follow, each extending the timeline by `span`.
                        // After the final pass the window drops and the
                        // clock runs on to the (extended) end — "play it
                        // n times in total, then continue with what
                        // follows".
                        let extra = n.saturating_sub(1).min(u32::MAX as i64) as u32;
                        c.loop_passes_left = extra;
                        if let Some(e) = c.end {
                            c.end = Some(e + span * extra as f64);
                        }
                        c.loop_window = if extra > 0 {
                            Some((start, span))
                        } else {
                            None
                        };
                    }
                }
            }
        }
        AudioCtl::Stop => {
            c.playing = false;
            c.end = Some(c.position());
            // A stopped loop must not keep folding the clock back into
            // its window — the end set above could then never be reached.
            c.loop_window = None;
            c.loop_passes_left = 0;
        }
        AudioCtl::SetVolume => {}
    }
}
