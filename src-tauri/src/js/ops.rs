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
use std::path::PathBuf;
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
}

impl RunKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            RunKind::Routine => "routine",
            RunKind::Task => "task",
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
    /// The worker's settle report, published at thread exit (tests wait
    /// on the condvar via `RunHandle::join`).
    pub settle: std::sync::Mutex<Option<super::worker::SettleInfo>>,
    pub settle_cv: std::sync::Condvar,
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
            settle: std::sync::Mutex::new(None),
            settle_cv: std::sync::Condvar::new(),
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
    /// The bytes side-channel (unused by the current op set; `tm:fs`'s
    /// byte APIs land here in a later phase).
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
            if run.is_attached() {
                // The webview starts the walk and reports `started`; the
                // pending-start registry maps that report back to this op
                // + tree so the worker can build the handle object.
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
                // Headless: silent nominal clock. `end` resolves after
                // the nominal duration; marks/zones fire when the clock
                // crosses their offsets; pause/seek adjust the clock.
                spawn_nominal_driver(run.clone(), handle.clone(), prepared.clone());
                send_worker(
                    &run,
                    WorkerMsg::AudioStarted { op_id: req.op_id, handle, tree: prepared },
                );
            }
        }
        OpKind::AudioControl { handle, ctl, name, value, position, span, n } => {
            if req.run.is_attached() {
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
    }
}

/// `log`'s detail stringification: strings pass through, anything else
/// serializes to JSON (the old runtime's rule).
fn json_detail_string(v: Value) -> String {
    match v {
        Value::String(s) => s,
        other => other.to_string(),
    }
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
                // window and the window's nodes re-arm.
                if let Some((start, span)) = c.loop_window {
                    let p = c.position();
                    if p >= start + span {
                        c.rebase(start + ((p - start) % span));
                        c.pending = c.loop_nodes.clone();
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
                        c.end = None;
                    }
                    Some(n) => {
                        c.end = Some(start + span * n.max(1) as f64);
                        // After the final pass, the rest of the script
                        // continues — modelled by clearing the window and
                        // letting the clock run to `end`.
                        c.loop_window = if n > 1 {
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
        }
        AudioCtl::SetVolume => {}
    }
}
