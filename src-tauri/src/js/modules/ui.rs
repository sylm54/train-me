//! `tm:ui` — stage, timing, user-visible stream.
//!
//! ```ts
//! export function wait(seconds: number): Promise<null>;
//! export function show(id: string, props: WidgetProps): Promise<WidgetHandle>;
//! export function hide(target: string | WidgetHandle): Promise<null>;
//! export function notify(text: string): Promise<null>;
//! export function fail(reason: string): never;   // throws synchronously
//! export function log(feature: string, action: string, details?: unknown): Promise<null>;
//! export const attached: boolean;
//! ```
//!
//! Headless degrade rules (uniform, documented): `show` resolves to a
//! stub handle for an already-gone widget — `w.done` and `w.once(event)`
//! resolve `null` immediately, `w.state` is the initial snapshot,
//! `w.set`/`w.on`/`w.remove` are no-ops (`w.save` rejects). `hide` and
//! the toast half of `notify` no-op (`notify` still logs activity).
//! Everything else works identically.

use boa_engine::object::builtins::JsPromise;
use boa_engine::object::JsObject;
use boa_engine::{Context, JsNativeError, JsResult, JsString, JsValue, NativeFunction};
use serde_json::{Map, Value};

use super::super::ops::{OpKind, OpRequest};
use super::super::worker::{define_getter, native_fn, props_to_json, SharedCore};

pub const EXPORTS: &[&str] = &["wait", "show", "hide", "notify", "fail", "log", "attached"];

pub fn build(core: &SharedCore, ctx: &mut Context) -> boa_engine::module::Module {
    super::synthetic_module(core, EXPORTS, build_export, ctx)
}

fn build_export(name: &str, core: &SharedCore, ctx: &mut Context) -> JsResult<JsValue> {
    match name {
        "wait" => Ok(method(core, ctx, ui_wait)),
        "show" => Ok(method(core, ctx, ui_show)),
        "hide" => Ok(method(core, ctx, ui_hide)),
        "notify" => Ok(method(core, ctx, ui_notify)),
        "fail" => Ok(method(core, ctx, ui_fail)),
        "log" => Ok(method(core, ctx, ui_log)),
        "attached" => Ok(JsValue::from(core.borrow().run.is_attached())),
        _ => Ok(JsValue::undefined()),
    }
}

/// A host method as a `JsValue` function (core pre-bound; the inner
/// closure may capture plain Rust data — same safety contract as
/// `worker::native_fn`).
pub(super) fn method<F>(core: &SharedCore, ctx: &mut Context, f: F) -> JsValue
where
    F: Fn(&JsValue, &[JsValue], &SharedCore, &mut Context) -> JsResult<JsValue> + 'static,
{
    native_fn(core, f).to_js_function(ctx.realm()).into()
}

// ── The functions ───────────────────────────────────────────────────────────

fn ui_wait(_this: &JsValue, args: &[JsValue], core: &SharedCore, ctx: &mut Context) -> JsResult<JsValue> {
    let secs = args
        .get(0)
        .cloned()
        .unwrap_or(JsValue::undefined())
        .to_number(ctx)?;
    if !secs.is_finite() || secs < 0.0 {
        return Err(JsNativeError::error()
            .with_message("wait() expects a number of seconds")
            .into());
    }
    Ok(spawn_op(core, ctx, OpKind::Wait { secs }))
}

fn ui_notify(_this: &JsValue, args: &[JsValue], core: &SharedCore, ctx: &mut Context) -> JsResult<JsValue> {
    let text = super::string_arg(args, 0, "notify", ctx)?;
    Ok(spawn_op(core, ctx, OpKind::Notify { text }))
}

/// `fail(reason)` records the reason (first-wins — even if the body
/// catches the throw and resolves anyway) and throws synchronously.
fn ui_fail(_this: &JsValue, args: &[JsValue], core: &SharedCore, ctx: &mut Context) -> JsResult<JsValue> {
    let reason = args
        .get(0)
        .cloned()
        .unwrap_or(JsValue::undefined())
        .to_string(ctx)?
        .to_std_string_escaped();
    let reason = if reason.is_empty() { "script called fail()".to_string() } else { reason };
    core.borrow().run.set_fail(reason.clone());
    Err(JsNativeError::error().with_message(reason).into())
}

fn ui_log(_this: &JsValue, args: &[JsValue], core: &SharedCore, ctx: &mut Context) -> JsResult<JsValue> {
    let feature = super::string_arg(args, 0, "log", ctx)?;
    let action = super::string_arg(args, 1, "log", ctx)?;
    // Absence is distinguished via args.len() before conversion — the
    // boundary is defined as undefined ≡ null.
    let details = if args.len() > 2 && !args[2].is_undefined() {
        Some(match args[2].to_json(ctx) {
            Ok(Some(json)) => json,
            _ => Value::Null,
        })
    } else {
        None
    };
    Ok(spawn_op(core, ctx, OpKind::Log { feature, action, details }))
}

fn ui_show(_this: &JsValue, args: &[JsValue], core: &SharedCore, ctx: &mut Context) -> JsResult<JsValue> {
    let id = super::string_arg(args, 0, "show", ctx)?;
    let props = match args.get(1) {
        Some(v) => props_to_json(v, ctx)?,
        None => Value::Null,
    };
    let headless = !core.borrow().run.is_attached();

    let created = core.borrow_mut().store.create(&id, &props);
    match created {
        Ok(record) => {
            // The add event carries the Rust-validated record.
            core.borrow().run.emit_seq(
                "tm-widget-op",
                Map::from_iter([
                    ("op".into(), Value::String("add".into())),
                    ("id".into(), Value::String(id.clone())),
                    ("record".into(), record.to_json()),
                ]),
            );
            let handle = build_widget_handle(ctx, core, &id, headless);
            Ok(JsValue::from(handle))
        }
        Err(e) => {
            // Author-facing validation error → the returned promise
            // rejects (the old bridge rejected the RPC the same way).
            Ok(JsPromise::reject(JsNativeError::error().with_message(e), ctx)?.into())
        }
    }
}

fn ui_hide(_this: &JsValue, args: &[JsValue], core: &SharedCore, ctx: &mut Context) -> JsResult<JsValue> {
    // A string id, or a handle object carrying `.id` (widget handles do;
    // audio handles' ids simply never match a widget).
    let id = match args.get(0) {
        Some(v) if v.is_object() => {
            let obj = v.as_object().expect("checked is_object");
            let id = obj.get(JsString::from("id"), ctx)?;
            if !id.is_string() {
                return Err(JsNativeError::error()
                    .with_message("hide: expected a widget id or handle")
                    .into());
            }
            id.to_string(ctx)?.to_std_string_escaped()
        }
        Some(v) => v.to_string(ctx)?.to_std_string_escaped(),
        None => {
            return Err(JsNativeError::error()
                .with_message("hide: expected a widget id or handle")
                .into())
        }
    };
    let removed = core.borrow_mut().store.remove(&id, ctx);
    if let Some(record) = removed {
        core.borrow().run.emit_seq(
            "tm-widget-op",
            Map::from_iter([
                ("op".into(), Value::String("remove".into())),
                ("id".into(), Value::String(record.id)),
            ]),
        );
    }
    Ok(JsPromise::resolve(JsValue::null(), ctx)?.into())
}

// ── Widget handles ──────────────────────────────────────────────────────────

/// `show`'s result — a native object over the id:
/// `w.id`, `await w.done` (null when removed), `w.state` (sync getter
/// over the worker-side snapshot cache), `w.set(patch)`,
/// `w.on(event, cb) → unsubscribe`, `await w.once(event)` (null when
/// removed), `w.remove()`, `w.save(name)`.
///
/// `stub` marks the headless shape: every widget is born removed.
pub(super) fn build_widget_handle(
    ctx: &mut Context,
    core: &SharedCore,
    id: &str,
    stub: bool,
) -> JsObject {
    let obj = JsObject::with_object_proto(ctx.intrinsics());
    obj.set(JsString::from("id"), super::super::worker::js_str(id), false, ctx)
        .expect("plain data property on a fresh object");

    // `done` — pending (settled by completion/removal) or pre-settled
    // null for stubs.
    if stub {
        let promise = JsPromise::resolve(JsValue::null(), ctx).expect("resolve null");
        obj.set(JsString::from("done"), promise, false, ctx).expect("set done");
        core.borrow_mut().store.mark_done_settled(id);
    } else {
        let (promise, resolvers) = JsPromise::new_pending(ctx);
        core.borrow_mut().store.attach_done(id, resolvers);
        obj.set(JsString::from("done"), promise, false, ctx).expect("set done");
    }

    // `state` — sync getter over the snapshot cache.
    {
        let core = core.clone();
        let id = id.to_string();
        let getter = unsafe {
            NativeFunction::from_closure(move |_, _, ctx| {
                let state = core.borrow().store.get(&id).map(|r| r.state.clone());
                match state {
                    Some(state) => {
                        Ok(JsValue::from_json(&Value::Object(state), ctx).unwrap_or(JsValue::null()))
                    }
                    None => Ok(JsValue::null()),
                }
            })
        };
        let _ = define_getter(&obj, "state", getter, ctx);
    }

    obj.set(
        JsString::from("set"),
        {
            let core = core.clone();
            let id = id.to_string();
            method(&core, ctx, move |this, args, core, ctx| {
                widget_set(this, args, core, ctx, &id, stub)
            })
        },
        false,
        ctx,
    )
    .expect("set");

    obj.set(
        JsString::from("on"),
        {
            let core = core.clone();
            let id = id.to_string();
            method(&core, ctx, move |this, args, core, ctx| widget_on(this, args, core, ctx, &id, stub))
        },
        false,
        ctx,
    )
    .expect("set on");

    obj.set(
        JsString::from("once"),
        {
            let core = core.clone();
            let id = id.to_string();
            method(&core, ctx, move |this, args, core, ctx| {
                widget_once(this, args, core, ctx, &id, stub)
            })
        },
        false,
        ctx,
    )
    .expect("set once");

    obj.set(
        JsString::from("remove"),
        {
            let core = core.clone();
            let id = id.to_string();
            method(&core, ctx, move |this, args, core, ctx| {
                widget_remove(this, args, core, ctx, &id)
            })
        },
        false,
        ctx,
    )
    .expect("set remove");

    obj.set(
        JsString::from("save"),
        {
            let core = core.clone();
            let id = id.to_string();
            method(&core, ctx, move |this, args, core, ctx| {
                widget_save(this, args, core, ctx, &id)
            })
        },
        false,
        ctx,
    )
    .expect("set save");

    obj
}

/// `w.set(patch)` — merge into the live widget's props, re-validate,
/// emit the merged new record.
fn widget_set(
    _this: &JsValue,
    args: &[JsValue],
    core: &SharedCore,
    ctx: &mut Context,
    id: &str,
    stub: bool,
) -> JsResult<JsValue> {
    let patch = match args.get(0) {
        Some(v) => props_to_json(v, ctx)?,
        None => Value::Null,
    };
    if stub {
        return Ok(JsPromise::resolve(JsValue::null(), ctx)?.into());
    }
    let patched = core.borrow_mut().store.apply_patch(id, &patch);
    match patched {
        Ok(record) => {
            core.borrow().run.emit_seq(
                "tm-widget-op",
                Map::from_iter([
                    ("op".into(), Value::String("patch".into())),
                    ("id".into(), Value::String(id.to_string())),
                    ("record".into(), record.to_json()),
                ]),
            );
            Ok(JsPromise::resolve(JsValue::null(), ctx)?.into())
        }
        Err(e) => Ok(JsPromise::reject(JsNativeError::error().with_message(e), ctx)?.into()),
    }
}

/// `w.on(event, cb) → unsubscribe` — the returned function removes the
/// subscription.
fn widget_on(
    _this: &JsValue,
    args: &[JsValue],
    core: &SharedCore,
    ctx: &mut Context,
    id: &str,
    stub: bool,
) -> JsResult<JsValue> {
    let event = super::string_arg(args, 0, "on", ctx)?;
    let cb = match args.get(1) {
        Some(v) if v.as_object().is_some_and(|o| o.is_callable()) => {
            v.clone()
        }
        _ => {
            return Err(JsNativeError::error()
                .with_message("on(event, cb): cb must be a function")
                .into())
        }
    };
    if stub {
        // A no-op unsubscribe.
        let noop = unsafe {
            NativeFunction::from_closure(|_, _, _| Ok(JsValue::undefined()))
        };
        return Ok(noop.to_js_function(ctx.realm()).into());
    }
    let cb_function = boa_engine::object::builtins::JsFunction::from_object(
        cb.clone().as_object().expect("checked callable"),
    )
    .ok_or_else(|| JsNativeError::error().with_message("on(event, cb): cb must be a function"))?;
    core.borrow_mut().store.push_on_sub(id, &event, cb_function.clone());

    // The unsubscribe function removes exactly this subscription (by
    // function-object identity).
    let core2 = core.clone();
    let off = unsafe {
        NativeFunction::from_closure(move |_, _, _| {
            core2.borrow_mut().store.remove_on_sub(&cb_function);
            Ok(JsValue::undefined())
        })
    };
    Ok(off.to_js_function(ctx.realm()).into())
}

/// `await w.once(event)` — consume a queued event or wait for the next
/// live one; null when the widget is removed.
fn widget_once(
    _this: &JsValue,
    args: &[JsValue],
    core: &SharedCore,
    ctx: &mut Context,
    id: &str,
    stub: bool,
) -> JsResult<JsValue> {
    let event = super::string_arg(args, 0, "once", ctx)?;
    if stub {
        return Ok(JsPromise::resolve(JsValue::null(), ctx)?.into());
    }
    if let Some(payload) = core.borrow_mut().store.take_queued(id, &event) {
        let js = JsValue::from_json(&payload, ctx)?;
        return Ok(JsPromise::resolve(js, ctx)?.into());
    }
    if !core.borrow().store.contains(id) {
        return Ok(JsPromise::resolve(JsValue::null(), ctx)?.into());
    }
    let (promise, resolvers) = JsPromise::new_pending(ctx);
    core.borrow_mut().store.push_waiter(id, &event, resolvers);
    Ok(promise.into())
}

/// `w.remove()` — hide by id (idempotent).
fn widget_remove(
    _this: &JsValue,
    _args: &[JsValue],
    core: &SharedCore,
    ctx: &mut Context,
    id: &str,
) -> JsResult<JsValue> {
    let removed = core.borrow_mut().store.remove(id, ctx);
    if let Some(record) = removed {
        core.borrow().run.emit_seq(
            "tm-widget-op",
            Map::from_iter([
                ("op".into(), Value::String("remove".into())),
                ("id".into(), Value::String(record.id)),
            ]),
        );
    }
    Ok(JsPromise::resolve(JsValue::null(), ctx)?.into())
}

/// `w.save(name)` — voice round-trip through the mounted widget.
fn widget_save(
    _this: &JsValue,
    args: &[JsValue],
    core: &SharedCore,
    ctx: &mut Context,
    id: &str,
) -> JsResult<JsValue> {
    let name = super::string_arg(args, 0, "save", ctx)?;
    Ok(spawn_op(core, ctx, OpKind::WidgetSave { widget_id: id.to_string(), name }))
}

// ── Op spawn helper ─────────────────────────────────────────────────────────

/// Create a pending promise, register its resolvers under a fresh op id,
/// and send the op. This is the shape every async host function follows.
pub(super) fn spawn_op(core: &SharedCore, ctx: &mut Context, kind: OpKind) -> JsValue {
    spawn_op_with_bytes(core, ctx, kind, Vec::new())
}

/// `spawn_op` with the bytes side-channel filled (`tm:fs`'s `writeBytes`
/// — arbitrary bytes never ride the JSON envelope, §2.1).
pub(super) fn spawn_op_with_bytes(
    core: &SharedCore,
    ctx: &mut Context,
    kind: OpKind,
    bytes: Vec<u8>,
) -> JsValue {
    let (promise, resolvers) = JsPromise::new_pending(ctx);
    let (run, op_tx) = {
        let run = core.borrow().run.clone();
        (run.clone(), run.op_tx.clone())
    };
    let op_id = run.next_op_id();
    core.borrow_mut().pending.insert(op_id, resolvers);
    let _ = op_tx.send(OpRequest {
        run,
        op_id,
        kind,
        args: Value::Null,
        _bytes: Some(bytes),
    });
    promise.into()
}
