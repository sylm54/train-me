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
//! export function importFile(opts?: { filters?: { name: string; extensions: string[] }[] }): Promise<{ name: string; bytes: Uint8Array; text: string | null } | null>;
//! export function exportFile(name: string, contents: string | Uint8Array, opts?: { mime?: string }): Promise<string | null>;
//! ```
//!
//! Every path is jailed under the sandbox root via `bash::resolve_under`
//! — traversal escapes are op errors. App-managed paths (§3.3) refuse
//! mutations: `activity.db` (+ its journal sidecars) and everything under
//! `docs/internal/` are app-owned and read-only to bodies; reads stay
//! open. `writeBytes` rides the op bridge's bytes side-channel (§2.1) —
//! arbitrary bytes never cross the JSON envelope.
//!
//! `importFile`/`exportFile` exchange files with the user through the
//! app's own dialogs — how an inventory, a journal or any other file a
//! body keeps gets shared between devices or backed up. A cancelled
//! import resolves `null`; a cancelled export rejects (a script must not
//! mistake "the user backed out" for a saved file). `exportFile` resolves
//! with a note (the Android share-sheet path names where the file went)
//! or `null`. Both need the app UI: headless runs reject.

use boa_engine::object::builtins::JsUint8Array;
use boa_engine::{Context, JsNativeError, JsResult, JsString, JsValue};
use serde_json::Value;

use super::super::ops::OpKind;
use super::super::worker::SharedCore;
use super::ui::{method, spawn_op, spawn_op_with_bytes};

pub const EXPORTS: &[&str] = &[
    "readText", "writeText", "appendText", "readBytes", "writeBytes", "list", "mkdir", "remove",
    "move", "copy", "exists", "importFile", "exportFile",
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
        "importFile" => Ok(method(core, ctx, fs_import_file)),
        "exportFile" => Ok(method(core, ctx, fs_export_file)),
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

/// `importFile(opts?)`: the app's open dialog, then the picked file's
/// bytes. `opts.filters` shapes the dialog's type filter
/// (`[{ name: "JSON", extensions: ["json"] }]`). A cancelled dialog
/// resolves `null`.
fn fs_import_file(_t: &JsValue, args: &[JsValue], core: &SharedCore, ctx: &mut Context) -> JsResult<JsValue> {
    let filters = match args.get(0) {
        Some(v) if !v.is_undefined() && !v.is_null() => match v.as_object() {
            Some(obj) => {
                let raw = obj.get(JsString::from("filters"), ctx)?;
                if raw.is_undefined() || raw.is_null() {
                    Vec::new()
                } else {
                    let Some(Value::Array(entries)) = raw.to_json(ctx)? else {
                        return Err(JsNativeError::typ()
                            .with_message(
                                "importFile: opts.filters must be an array of { name, extensions }",
                            )
                            .into());
                    };
                    let mut filters = Vec::new();
                    for entry in entries {
                        let (Some(name), Some(Value::Array(extensions))) = (
                            entry.get("name").and_then(Value::as_str),
                            entry.get("extensions"),
                        ) else {
                            return Err(JsNativeError::typ()
                                .with_message(
                                    "importFile: each filter is { name: string, extensions: string[] }",
                                )
                                .into());
                        };
                        let extensions = extensions
                            .iter()
                            .map(|e| {
                                e.as_str().map(str::trim).filter(|s| !s.is_empty()).map(|s| {
                                    s.strip_prefix('.').unwrap_or(s).to_ascii_lowercase()
                                })
                            })
                            .collect::<Option<Vec<String>>>();
                        let Some(extensions) = extensions else {
                            return Err(JsNativeError::typ()
                                .with_message("importFile: filter extensions must be strings")
                                .into());
                        };
                        filters.push((name.to_string(), extensions));
                    }
                    filters
                }
            }
            None => {
                return Err(JsNativeError::typ()
                    .with_message(
                        "importFile: opts must be an object ({ filters?: { name, extensions }[] })",
                    )
                    .into())
            }
        },
        _ => Vec::new(),
    };
    Ok(spawn_op(core, ctx, OpKind::FsImportFile { filters }))
}

/// `exportFile(name, contents, opts?)`: the app's save dialog (desktop)
/// or the Downloads + share-sheet path (Android). A string payload rides
/// the JSON envelope, a `Uint8Array` the bytes side channel.
fn fs_export_file(_t: &JsValue, args: &[JsValue], core: &SharedCore, ctx: &mut Context) -> JsResult<JsValue> {
    let name = super::string_arg(args, 0, "exportFile", ctx)?;
    let payload = args.get(1).cloned().unwrap_or(JsValue::undefined());
    let (text, bytes) = if let Some(obj) = payload.as_object() {
        if JsUint8Array::from_object(obj.clone()).is_ok() {
            (None, uint8array_bytes(payload, ctx)?)
        } else {
            (Some(payload.to_string(ctx)?.to_std_string_escaped()), Vec::new())
        }
    } else {
        (Some(payload.to_string(ctx)?.to_std_string_escaped()), Vec::new())
    };
    let mime = match args.get(2) {
        Some(v) if !v.is_undefined() && !v.is_null() => match v.as_object() {
            Some(obj) => {
                let m = obj.get(JsString::from("mime"), ctx)?;
                if m.is_undefined() || m.is_null() {
                    None
                } else {
                    Some(m.to_string(ctx)?.to_std_string_escaped())
                }
            }
            None => {
                return Err(JsNativeError::typ()
                    .with_message("exportFile: opts must be an object ({ mime?: string })")
                    .into())
            }
        },
        _ => None,
    };
    Ok(spawn_op_with_bytes(
        core,
        ctx,
        OpKind::FsExportFile { name, text, mime },
        bytes,
    ))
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
