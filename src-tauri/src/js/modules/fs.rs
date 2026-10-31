//! `tm:fs` — general files under the agent sandbox root (`agent_data/`).
//!
//! ```ts
//! export function readText(path: string): Promise<string>;
//! export function writeText(path: string, contents: string): Promise<null>;
//! export function appendText(path: string, contents: string): Promise<null>;
//! export function readBytes(path: string): Promise<Uint8Array>;
//! export function writeBytes(path: string, bytes: Uint8Array): Promise<null>;
//! export function list(path?: string): Promise<FileEntry[]>;
//! export function mkdir(path: string): Promise<null>;
//! export function remove(path: string): Promise<null>;
//! export function move(from: string, to: string): Promise<null>;
//! export function copy(from: string, to: string): Promise<null>;
//! export function exists(path: string): Promise<boolean>;
//! ```
//!
//! Every path is jailed under the sandbox root via `bash::resolve_under`
//! — traversal escapes are op errors. App-managed paths (§3.3) refuse
//! mutations: `activity.db` (+ its journal sidecars) and everything under
//! `docs/internal/` are app-owned and read-only to bodies; reads stay
//! open. `writeBytes` rides the op bridge's bytes side-channel (§2.1) —
//! arbitrary bytes never cross the JSON envelope.

use boa_engine::object::builtins::JsUint8Array;
use boa_engine::{Context, JsNativeError, JsResult, JsValue};

use super::super::ops::OpKind;
use super::super::worker::SharedCore;
use super::ui::{method, spawn_op, spawn_op_with_bytes};

pub const EXPORTS: &[&str] = &[
    "readText", "writeText", "appendText", "readBytes", "writeBytes", "list", "mkdir", "remove",
    "move", "copy", "exists",
];

pub fn build(core: &SharedCore, ctx: &mut Context) -> boa_engine::module::Module {
    super::synthetic_module(core, EXPORTS, build_export, ctx)
}

fn build_export(name: &str, core: &SharedCore, ctx: &mut Context) -> JsResult<JsValue> {
    match name {
        "readText" => Ok(method(core, ctx, fs_read_text)),
        "writeText" => Ok(method(core, ctx, fs_write_text)),
        "appendText" => Ok(method(core, ctx, fs_append_text)),
        "readBytes" => Ok(method(core, ctx, fs_read_bytes)),
        "writeBytes" => Ok(method(core, ctx, fs_write_bytes)),
        "list" => Ok(method(core, ctx, fs_list)),
        "mkdir" => Ok(method(core, ctx, fs_mkdir)),
        "remove" => Ok(method(core, ctx, fs_remove)),
        "move" => Ok(method(core, ctx, fs_move)),
        "copy" => Ok(method(core, ctx, fs_copy)),
        "exists" => Ok(method(core, ctx, fs_exists)),
        _ => Ok(JsValue::undefined()),
    }
}

fn fs_read_text(_t: &JsValue, args: &[JsValue], core: &SharedCore, ctx: &mut Context) -> JsResult<JsValue> {
    let path = super::string_arg(args, 0, "readText", ctx)?;
    Ok(spawn_op(core, ctx, OpKind::FsReadText { path }))
}

fn fs_write_text(_t: &JsValue, args: &[JsValue], core: &SharedCore, ctx: &mut Context) -> JsResult<JsValue> {
    let path = super::string_arg(args, 0, "writeText", ctx)?;
    // Contents may be any string, including empty — convert, don't
    // require non-empty.
    let contents = args
        .get(1)
        .cloned()
        .unwrap_or(JsValue::undefined())
        .to_string(ctx)?
        .to_std_string_escaped();
    Ok(spawn_op(core, ctx, OpKind::FsWriteText { path, contents }))
}

fn fs_append_text(_t: &JsValue, args: &[JsValue], core: &SharedCore, ctx: &mut Context) -> JsResult<JsValue> {
    let path = super::string_arg(args, 0, "appendText", ctx)?;
    let contents = args
        .get(1)
        .cloned()
        .unwrap_or(JsValue::undefined())
        .to_string(ctx)?
        .to_std_string_escaped();
    Ok(spawn_op(core, ctx, OpKind::FsAppendText { path, contents }))
}

fn fs_read_bytes(_t: &JsValue, args: &[JsValue], core: &SharedCore, ctx: &mut Context) -> JsResult<JsValue> {
    let path = super::string_arg(args, 0, "readBytes", ctx)?;
    Ok(spawn_op(core, ctx, OpKind::FsReadBytes { path }))
}

fn fs_write_bytes(_t: &JsValue, args: &[JsValue], core: &SharedCore, ctx: &mut Context) -> JsResult<JsValue> {
    let path = super::string_arg(args, 0, "writeBytes", ctx)?;
    let bytes = uint8array_bytes(args.get(1).cloned().unwrap_or(JsValue::undefined()), ctx)?;
    Ok(spawn_op_with_bytes(
        core,
        ctx,
        OpKind::FsWriteBytes { path },
        bytes,
    ))
}

fn fs_list(_t: &JsValue, args: &[JsValue], core: &SharedCore, ctx: &mut Context) -> JsResult<JsValue> {
    // The path is optional: `list()` lists the sandbox root.
    let path = match args.get(0) {
        Some(v) if !v.is_undefined() && !v.is_null() => {
            Some(super::string_arg(args, 0, "list", ctx)?)
        }
        _ => None,
    };
    Ok(spawn_op(core, ctx, OpKind::FsList { path }))
}

fn fs_mkdir(_t: &JsValue, args: &[JsValue], core: &SharedCore, ctx: &mut Context) -> JsResult<JsValue> {
    let path = super::string_arg(args, 0, "mkdir", ctx)?;
    Ok(spawn_op(core, ctx, OpKind::FsMkdir { path }))
}

fn fs_remove(_t: &JsValue, args: &[JsValue], core: &SharedCore, ctx: &mut Context) -> JsResult<JsValue> {
    let path = super::string_arg(args, 0, "remove", ctx)?;
    Ok(spawn_op(core, ctx, OpKind::FsRemove { path }))
}

fn fs_move(_t: &JsValue, args: &[JsValue], core: &SharedCore, ctx: &mut Context) -> JsResult<JsValue> {
    let from = super::string_arg(args, 0, "move", ctx)?;
    let to = super::string_arg(args, 1, "move", ctx)?;
    Ok(spawn_op(core, ctx, OpKind::FsMove { from, to }))
}

fn fs_copy(_t: &JsValue, args: &[JsValue], core: &SharedCore, ctx: &mut Context) -> JsResult<JsValue> {
    let from = super::string_arg(args, 0, "copy", ctx)?;
    let to = super::string_arg(args, 1, "copy", ctx)?;
    Ok(spawn_op(core, ctx, OpKind::FsCopy { from, to }))
}

fn fs_exists(_t: &JsValue, args: &[JsValue], core: &SharedCore, ctx: &mut Context) -> JsResult<JsValue> {
    let path = super::string_arg(args, 0, "exists", ctx)?;
    Ok(spawn_op(core, ctx, OpKind::FsExists { path }))
}

/// A `Uint8Array` argument → raw bytes (a view's window is respected).
fn uint8array_bytes(v: JsValue, ctx: &mut Context) -> JsResult<Vec<u8>> {
    let Some(obj) = v.as_object() else {
        return Err(JsNativeError::typ()
            .with_message("writeBytes: expected a Uint8Array")
            .into());
    };
    let array = JsUint8Array::from_object(obj).map_err(|_| {
        JsNativeError::typ().with_message("writeBytes: expected a Uint8Array")
    })?;
    array
        .to_vec(ctx)
        .map_err(|e| JsNativeError::error().with_message(format!("writeBytes: {e}")).into())
}
