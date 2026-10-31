//! `tm:audio` — prerendered TTS scripts.
//!
//! ```ts
//! export function prepare(src: string): Promise<null>;
//! export function play(src: string): Promise<AudioHandle>;
//! ```
//!
//! The `AudioHandle` object (`play`'s result): `pause`/`resume`/`stop`/
//! `setVolume`/`setSpeed`, `position`/`duration`/`playing` sync getters
//! over the worker-side nominal cache, `await end`, `mark`/`zone`
//! (resolve on the boundary — null if playback ends first),
//! `timeUntil(name)` (promise of nominal seconds), `seek(name)`,
//! `loopZone(name, n?)`.
//!
//! Rust holds the truth: `play` resolves when the webview reports
//! `started` (immediately in headless mode); `end`/`mark`/`zone` settle
//! on Rust's receipt of `ended`/`node` events; positions come from the
//! webview's ~5 Hz reports (or the headless nominal clock).

use boa_engine::object::builtins::JsPromise;
use boa_engine::object::JsObject;
use boa_engine::{Context, JsError, JsNativeError, JsResult, JsString, JsValue, NativeFunction};
use serde_json::Value;

use super::super::audio::{find_node_path, segment_duration, Phase};
use super::super::ops::{AudioCtl, OpKind, OpRequest};
use super::super::worker::{define_getter, native_fn, SharedCore};
use super::ui::{method, spawn_op};

pub const EXPORTS: &[&str] = &["prepare", "play"];

pub fn build(core: &SharedCore, ctx: &mut Context) -> boa_engine::module::Module {
    super::synthetic_module(core, EXPORTS, build_export, ctx)
}

fn build_export(name: &str, core: &SharedCore, ctx: &mut Context) -> JsResult<JsValue> {
    match name {
        "prepare" => Ok(method(core, ctx, audio_prepare)),
        "play" => Ok(method(core, ctx, audio_play)),
        _ => Ok(JsValue::undefined()),
    }
}

fn audio_prepare(_this: &JsValue, args: &[JsValue], core: &SharedCore, ctx: &mut Context) -> JsResult<JsValue> {
    let src = super::string_arg(args, 0, "prepare", ctx)?;
    Ok(spawn_op(core, ctx, OpKind::AudioPrepare { src }))
}

fn audio_play(_this: &JsValue, args: &[JsValue], core: &SharedCore, ctx: &mut Context) -> JsResult<JsValue> {
    let src = super::string_arg(args, 0, "play", ctx)?;
    // The handle id is minted worker-side so the (dispatcher-computed)
    // tree can be registered against it when audibility is reported.
    let handle = core.borrow_mut().next_audio_id();
    Ok(spawn_op(core, ctx, OpKind::AudioPlay { src, handle }))
}

// ── Handle-method plumbing ──────────────────────────────────────────────────

/// A handle method: like `ui::method` but with the handle id appended
/// as the last parameter (each closure owns its id copy).
fn handle_method<F>(core: &SharedCore, ctx: &mut Context, id: &str, f: F) -> JsValue
where
    F: Fn(&JsValue, &[JsValue], &SharedCore, &mut Context, &str) -> JsResult<JsValue> + 'static,
{
    let core = core.clone();
    let id = id.to_string();
    let g = move |this: &JsValue, args: &[JsValue], core: &SharedCore, ctx: &mut Context| {
        f(this, args, core, ctx, &id)
    };
    native_fn(&core, g).to_js_function(ctx.realm()).into()
}

// ── The handle object ───────────────────────────────────────────────────────

/// Build the native `AudioHandle` object for a registered entry. The
/// `end` promise is created eagerly with the handle (the entry exists
/// before `play` resolves, so `await h.end` always lands).
pub(crate) fn build_audio_handle(
    ctx: &mut Context,
    core: &SharedCore,
    id: &str,
    end_promise: JsPromise,
) -> JsObject {
    let obj = JsObject::with_object_proto(ctx.intrinsics());
    obj.set(JsString::from("id"), super::super::worker::js_str(id), false, ctx)
        .expect("plain data property");
    // The marker props conversion keys on this: a live handle crossing
    // widget props becomes `{ "__audioRef": id }` (a promise-carrying
    // object can never cross the JSON boundary).
    obj.set(JsString::from("__audio"), super::super::worker::js_str(id), false, ctx)
        .expect("plain data property");
    obj.set(JsString::from("end"), end_promise, false, ctx).expect("set end");

    // Sync getters over the worker-side nominal cache.
    for (name, which) in [("position", 0u8), ("duration", 1), ("playing", 2)] {
        let core = core.clone();
        let id = id.to_string();
        let getter = unsafe {
            NativeFunction::from_closure(move |_, _, _| {
                let core = core.borrow();
                Ok(core
                    .audio
                    .get(&id)
                    .map(|e| match which {
                        0 => JsValue::from(e.position),
                        // Unbounded scripts read as Infinity — the old
                        // handle contract (the chrome shows ∞).
                        1 => JsValue::from(e.tree.duration),
                        _ => JsValue::from(e.phase == Phase::Playing),
                    })
                    .unwrap_or(JsValue::from(0)))
            })
        };
        let _ = define_getter(&obj, name, getter, ctx);
    }

    let setters: &[(&str, HandleFn)] = &[
        ("pause", h_pause),
        ("resume", h_resume),
        ("stop", h_stop),
        ("setVolume", h_set_volume),
        ("setSpeed", h_set_speed),
        ("mark", h_mark),
        ("zone", h_zone),
        ("timeUntil", h_time_until),
        ("seek", h_seek),
        ("loopZone", h_loop_zone),
    ];
    for (name, f) in setters {
        obj.set(JsString::from(*name), handle_method(core, ctx, id, *f), false, ctx)
            .expect("set method");
    }
    obj
}

type HandleFn = fn(&JsValue, &[JsValue], &SharedCore, &mut Context, &str) -> JsResult<JsValue>;

// ── Handle methods ──────────────────────────────────────────────────────────

fn h_pause(_this: &JsValue, _args: &[JsValue], core: &SharedCore, _ctx: &mut Context, id: &str) -> JsResult<JsValue> {
    apply_audio_ctl_ctxless(core, id, &AudioCtl::Pause, None, None, None, None, None);
    null_promise(_ctx)
}

fn h_resume(_this: &JsValue, _args: &[JsValue], core: &SharedCore, _ctx: &mut Context, id: &str) -> JsResult<JsValue> {
    apply_audio_ctl_ctxless(core, id, &AudioCtl::Resume, None, None, None, None, None);
    null_promise(_ctx)
}

fn h_stop(_this: &JsValue, _args: &[JsValue], core: &SharedCore, ctx: &mut Context, id: &str) -> JsResult<JsValue> {
    // Stop settles `end` and pending mark/zone waiters right here — the
    // webview/nominal side just destroys the player.
    super::super::worker::settle_audio_end(core, id, ctx, None);
    let (run, op_tx) = {
        let run = core.borrow().run.clone();
        (run.clone(), run.op_tx.clone())
    };
    let _ = op_tx.send(OpRequest {
        run,
        op_id: 0, // fire-and-forget (no promise to complete)
        kind: OpKind::AudioControl {
            handle: id.to_string(),
            ctl: AudioCtl::Stop,
            name: None,
            value: None,
            position: None,
            span: None,
            n: None,
        },
        args: Value::Null,
        _bytes: None,
    });
    null_promise(ctx)
}

fn h_set_volume(_this: &JsValue, args: &[JsValue], core: &SharedCore, ctx: &mut Context, id: &str) -> JsResult<JsValue> {
    let v = args.get(0).cloned().unwrap_or(JsValue::undefined()).to_number(ctx)?;
    if !v.is_finite() || !(0.0..=1.0).contains(&v) {
        return Err(JsNativeError::error().with_message("setVolume expects a number 0..1").into());
    }
    apply_audio_ctl_ctxless(core, id, &AudioCtl::SetVolume, Some(v), None, None, None, None);
    null_promise(ctx)
}

fn h_set_speed(_this: &JsValue, args: &[JsValue], core: &SharedCore, ctx: &mut Context, id: &str) -> JsResult<JsValue> {
    let rate = args.get(0).cloned().unwrap_or(JsValue::undefined()).to_number(ctx)?;
    if !rate.is_finite() {
        return Err(JsNativeError::error().with_message("setSpeed expects a number").into());
    }
    apply_audio_ctl_ctxless(core, id, &AudioCtl::SetSpeed, Some(rate), None, None, None, None);
    null_promise(ctx)
}

/// `await h.mark(name)` / `await h.zone(name)` — resolve on entry,
/// immediately when already crossed, null if playback ends first.
fn h_mark(_this: &JsValue, args: &[JsValue], core: &SharedCore, ctx: &mut Context, id: &str) -> JsResult<JsValue> {
    wait_node(core, ctx, id, args)
}

fn h_zone(_this: &JsValue, args: &[JsValue], core: &SharedCore, ctx: &mut Context, id: &str) -> JsResult<JsValue> {
    wait_node(core, ctx, id, args)
}

fn wait_node(core: &SharedCore, ctx: &mut Context, id: &str, args: &[JsValue]) -> JsResult<JsValue> {
    let name = super::string_arg(args, 0, "mark/zone", ctx)?;
    let (known, already, ended) = {
        let core = core.borrow();
        match core.audio.get(id) {
            Some(e) => (true, e.passed.contains(&name), e.phase == Phase::Ended),
            None => (false, false, false),
        }
    };
    if !known {
        return Err(JsNativeError::error()
            .with_message(format!("audio handle {id}: no such handle"))
            .into());
    }
    if !known || already || ended {
        return null_promise(ctx);
    }
    let (promise, resolvers) = JsPromise::new_pending(ctx);
    core.borrow_mut()
        .audio
        .get_mut(id)
        .expect("checked above")
        .waiters
        .entry(name)
        .or_default()
        .push(resolvers);
    Ok(promise.into())
}

/// `h.timeUntil(name)` — promise of nominal seconds until the boundary
/// (≥ 0).
fn h_time_until(_this: &JsValue, args: &[JsValue], core: &SharedCore, ctx: &mut Context, id: &str) -> JsResult<JsValue> {
    let name = super::string_arg(args, 0, "timeUntil", ctx)?;
    let result = {
        let core = core.borrow();
        core.audio
            .get(id)
            .ok_or_else(|| format!("audio handle {id}: no such handle"))
            .and_then(|entry| entry.time_until(&name))
    };
    match result {
        Ok(secs) => Ok(JsPromise::resolve(JsValue::from(secs), ctx)?.into()),
        Err(e) => Ok(JsPromise::reject(JsNativeError::error().with_message(e), ctx)?.into()),
    }
}

/// `h.seek(name)` — restart the walk at that zone/mark; everything
/// before it (and any background layers enclosing the position) is
/// dropped.
fn h_seek(_this: &JsValue, args: &[JsValue], core: &SharedCore, ctx: &mut Context, id: &str) -> JsResult<JsValue> {
    let name = super::string_arg(args, 0, "seek", ctx)?;
    let offset = seek_math(core, id, &name)?;
    apply_audio_ctl_ctxless(core, id, &AudioCtl::Seek, None, Some(offset), None, None, Some(name));
    null_promise(ctx)
}

/// `h.loopZone(name, n?)` — restart at the zone and play it `n` times in
/// total (omit `n` = until `stop()`/`seek`), then continue with whatever
/// follows it.
fn h_loop_zone(_this: &JsValue, args: &[JsValue], core: &SharedCore, ctx: &mut Context, id: &str) -> JsResult<JsValue> {
    let name = super::string_arg(args, 0, "loopZone", ctx)?;
    let n = match args.get(1) {
        None => None,
        Some(v) if v.is_undefined() || v.is_null() => None,
        Some(v) => {
            let n = v.to_number(ctx)?;
            if !n.is_finite() || n.fract() != 0.0 || n < 1.0 {
                return Err(JsNativeError::error()
                    .with_message("loopZone expects a whole number of passes ≥ 1 (or omit n to loop until stop/seek)")
                    .into());
            }
            Some(n as i64)
        }
    };
    let (offset, span) = loop_math(core, id, &name)?;
    apply_audio_ctl_ctxless(core, id, &AudioCtl::LoopZone, None, Some(offset), Some(span), n, Some(name));
    null_promise(ctx)
}

// ── Worker-side math + control application ──────────────────────────────────

fn null_promise(ctx: &mut Context) -> JsResult<JsValue> {
    Ok(JsPromise::resolve(JsValue::null(), ctx)?.into())
}

/// Seek target offset (validates the name + live phase).
fn seek_math(core: &SharedCore, id: &str, name: &str) -> Result<f64, JsError> {
    let core = core.borrow();
    let entry = core
        .audio
        .get(id)
        .ok_or_else(|| JsNativeError::error().with_message(format!("audio handle {id}: no such handle")))?;
    if entry.phase == Phase::Ended {
        return Err(JsNativeError::error()
            .with_message(format!("seek(\"{name}\"): playback already ended"))
            .into());
    }
    super::super::audio::offset_of_name(&entry.tree.root, &entry.src, name)
        .map_err(|e| JsNativeError::error().with_message(e).into())
}

/// LoopZone math: `(zone offset, one pass duration)` — the target must
/// be a `<zone>`.
fn loop_math(core: &SharedCore, id: &str, name: &str) -> Result<(f64, f64), JsError> {
    let core = core.borrow();
    let entry = core
        .audio
        .get(id)
        .ok_or_else(|| JsNativeError::error().with_message(format!("audio handle {id}: no such handle")))?;
    if entry.phase == Phase::Ended {
        return Err(JsNativeError::error()
            .with_message(format!("loopZone(\"{name}\"): playback already ended"))
            .into());
    }
    let path = find_node_path(&entry.tree.root, name).ok_or_else(|| {
        JsNativeError::error().with_message(format!("no zone or mark named \"{name}\" in {}", entry.src))
    })?;
    let target = *path.last().expect("non-empty path");
    let span = segment_duration(target);
    let offset = super::super::audio::nominal_offset_of(&path);
    Ok((offset, span))
}

/// Compute the seek/loopZone math for a chrome-strip control (which
/// arrives with only the name). Returns `(position, span, n)` with the
/// latter two set only for loopZone.
pub(crate) fn ctl_math(
    core: &SharedCore,
    handle: &str,
    ctl: &AudioCtl,
    name: Option<&str>,
    n: Option<i64>,
) -> (Option<f64>, Option<f64>, Option<i64>) {
    let Some(name) = name else { return (None, None, n) };
    match ctl {
        AudioCtl::Seek => match seek_math(core, handle, name) {
            Ok(offset) => (Some(offset), None, None),
            Err(_) => (None, None, None),
        },
        AudioCtl::LoopZone => match loop_math(core, handle, name) {
            Ok((offset, span)) => (Some(offset), Some(span), n),
            Err(_) => (None, None, None),
        },
        _ => (None, None, n),
    }
}

/// The control application (used by the script methods and the
/// chrome-strip `WorkerMsg::AudioCtl` path): update the worker-side
/// cache/phase, then send the delivery op (the attached dispatcher turns
/// it into a `tm-audio-op`; headless adjusts the nominal clock). `name`
/// rides the op so the webview can cut its own tree on seek/loopZone.
pub(crate) fn apply_audio_ctl_ctxless(
    core: &SharedCore,
    handle: &str,
    ctl: &AudioCtl,
    value: Option<f64>,
    position: Option<f64>,
    span: Option<f64>,
    n: Option<i64>,
    name: Option<String>,
) {
    // Worker-side cache updates.
    {
        let mut core = core.borrow_mut();
        if let Some(entry) = core.audio.get_mut(handle) {
            match ctl {
                AudioCtl::Pause => {
                    if entry.phase == Phase::Playing {
                        entry.phase = Phase::Paused;
                    }
                }
                AudioCtl::Resume => {
                    if entry.phase == Phase::Paused {
                        entry.phase = Phase::Playing;
                    }
                }
                AudioCtl::Seek | AudioCtl::LoopZone => {
                    if let Some(offset) = position {
                        entry.position = offset;
                        entry.phase = Phase::Playing;
                    }
                }
                _ => {}
            }
        }
    }
    let (run, op_tx) = {
        let run = core.borrow().run.clone();
        (run.clone(), run.op_tx.clone())
    };
    let _ = op_tx.send(OpRequest {
        run,
        op_id: 0, // fire-and-forget delivery (no promise to complete)
        kind: OpKind::AudioControl {
            handle: handle.to_string(),
            ctl: ctl.clone(),
            name,
            value,
            position,
            span,
            n,
        },
        args: Value::Null,
        _bytes: None,
    });
}
