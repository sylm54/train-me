//! `tm:setup` — the onboarding script's install access. Importable on
//! onboarding runs ONLY (`RunKind::Onboarding`); in any other run the
//! import is a load error saying so (`js/loader.rs`).
//!
//! ```ts
//! export const framework: { id: string; name: string; version: string; description: string };
//! export function parts(): Promise<string[]>;
//! export function loaded(): Promise<{ part: string; filter: string | null }[]>;
//! export function load(part: string, filter?: string): Promise<{ prompts: number; agentFiles: number; preserved: number }>;
//! export function unload(part: string, filter?: string): Promise<{ prompts: number; agentFiles: number }>;
//! export function listPrompts(path?: string): Promise<FileEntry[]>;
//! export function readPrompt(path: string): Promise<string>;
//! export function writePrompt(path: string, contents: string): Promise<null>;
//! export function appendPrompt(path: string, contents: string): Promise<null>;
//! export function editPrompt(path: string, oldString: string, newString: string, opts?: { all?: boolean }): Promise<{ path: string; replacements: number; bytes: number }>;
//! export function removePrompt(path: string): Promise<null>;
//! ```
//!
//! Two halves. **Parts** — `parts()` lists what the framework package
//! ships beyond `base/`; `load(part, filter?)` merges one into the live
//! install (`prompts/` → prompt store, `agent_files/` → sandbox), the
//! filter being a destination-relative glob (`rules/*.md`, `prompts/*.md`,
//! `hypnos/**`) that narrows the copy; `unload` takes a load back out;
//! `loaded()` is the current selection and opens on what an earlier setup
//! left installed. **Prompt files** — the `*Prompt` functions address the
//! prompt store (`<data_dir>/prompts`), jailed like `tm:fs`: traversal
//! escapes are op errors. That is how answers reach the agent: the script
//! writes them into the prompt files the system prompt includes.

use boa_engine::module::{Module, SyntheticModuleInitializer};
use boa_engine::{Context, JsNativeError, JsResult, JsString, JsValue};

use super::super::ops::OpKind;
use super::super::worker::SharedCore;
use super::ui::{method, spawn_op};
use super::CoreCapture;

pub const EXPORTS: &[&str] = &[
    "framework",
    "parts",
    "loaded",
    "load",
    "unload",
    "listPrompts",
    "readPrompt",
    "writePrompt",
    "appendPrompt",
    "editPrompt",
    "removePrompt",
];

pub fn build(core: &SharedCore, ctx: &mut Context) -> Module {
    // `framework` is plain data baked into the module at start (the same
    // traceable-capture pattern as `tm:data`'s `vars`); the functions
    // need the worker-core wrapper.
    let framework = core
        .borrow()
        .run
        .setup
        .as_ref()
        .map(|setup| JsValue::from_json(&setup.framework, ctx).unwrap_or(JsValue::null()))
        .unwrap_or(JsValue::null());

    let names: Vec<JsString> = EXPORTS.iter().map(|s| JsString::from(*s)).collect();
    Module::synthetic(
        &names,
        SyntheticModuleInitializer::from_copy_closure_with_captures(
            |m, (core, framework): &(CoreCapture, JsValue), ctx| {
                m.set_export(&JsString::from("framework"), framework.clone())?;
                m.set_export(&JsString::from("parts"), method(&core.0, ctx, setup_parts))?;
                m.set_export(&JsString::from("loaded"), method(&core.0, ctx, setup_loaded))?;
                m.set_export(&JsString::from("load"), method(&core.0, ctx, setup_load))?;
                m.set_export(&JsString::from("unload"), method(&core.0, ctx, setup_unload))?;
                m.set_export(
                    &JsString::from("listPrompts"),
                    method(&core.0, ctx, setup_list_prompts),
                )?;
                m.set_export(
                    &JsString::from("readPrompt"),
                    method(&core.0, ctx, setup_read_prompt),
                )?;
                m.set_export(
                    &JsString::from("writePrompt"),
                    method(&core.0, ctx, setup_write_prompt),
                )?;
                m.set_export(
                    &JsString::from("appendPrompt"),
                    method(&core.0, ctx, setup_append_prompt),
                )?;
                m.set_export(
                    &JsString::from("editPrompt"),
                    method(&core.0, ctx, setup_edit_prompt),
                )?;
                m.set_export(
                    &JsString::from("removePrompt"),
                    method(&core.0, ctx, setup_remove_prompt),
                )?;
                Ok(())
            },
            (CoreCapture(core.clone()), framework),
        ),
        None,
        None,
        ctx,
    )
}

fn setup_parts(_t: &JsValue, _args: &[JsValue], core: &SharedCore, ctx: &mut Context) -> JsResult<JsValue> {
    Ok(spawn_op(core, ctx, OpKind::SetupParts))
}

fn setup_loaded(_t: &JsValue, _args: &[JsValue], core: &SharedCore, ctx: &mut Context) -> JsResult<JsValue> {
    Ok(spawn_op(core, ctx, OpKind::SetupLoaded))
}

fn setup_load(_t: &JsValue, args: &[JsValue], core: &SharedCore, ctx: &mut Context) -> JsResult<JsValue> {
    let part = super::string_arg(args, 0, "load", ctx)?;
    let filter = opt_string_arg(args, 1, ctx)?;
    Ok(spawn_op(core, ctx, OpKind::SetupLoad { part, filter }))
}

fn setup_unload(_t: &JsValue, args: &[JsValue], core: &SharedCore, ctx: &mut Context) -> JsResult<JsValue> {
    let part = super::string_arg(args, 0, "unload", ctx)?;
    let filter = opt_string_arg(args, 1, ctx)?;
    Ok(spawn_op(core, ctx, OpKind::SetupUnload { part, filter }))
}

fn setup_list_prompts(_t: &JsValue, args: &[JsValue], core: &SharedCore, ctx: &mut Context) -> JsResult<JsValue> {
    let path = match args.get(0) {
        Some(v) if !v.is_undefined() && !v.is_null() => Some(super::string_arg(args, 0, "listPrompts", ctx)?),
        _ => None,
    };
    Ok(spawn_op(core, ctx, OpKind::PromptList { path }))
}

fn setup_read_prompt(_t: &JsValue, args: &[JsValue], core: &SharedCore, ctx: &mut Context) -> JsResult<JsValue> {
    let path = super::string_arg(args, 0, "readPrompt", ctx)?;
    Ok(spawn_op(core, ctx, OpKind::PromptRead { path }))
}

fn setup_write_prompt(_t: &JsValue, args: &[JsValue], core: &SharedCore, ctx: &mut Context) -> JsResult<JsValue> {
    let path = super::string_arg(args, 0, "writePrompt", ctx)?;
    let contents = contents_arg(args, 1, ctx)?;
    Ok(spawn_op(core, ctx, OpKind::PromptWrite { path, contents }))
}

fn setup_append_prompt(_t: &JsValue, args: &[JsValue], core: &SharedCore, ctx: &mut Context) -> JsResult<JsValue> {
    let path = super::string_arg(args, 0, "appendPrompt", ctx)?;
    let contents = contents_arg(args, 1, ctx)?;
    Ok(spawn_op(core, ctx, OpKind::PromptAppend { path, contents }))
}

fn setup_edit_prompt(_t: &JsValue, args: &[JsValue], core: &SharedCore, ctx: &mut Context) -> JsResult<JsValue> {
    let path = super::string_arg(args, 0, "editPrompt", ctx)?;
    let old = super::string_arg(args, 1, "editPrompt", ctx)?;
    let new = contents_arg(args, 2, ctx)?;
    // `opts.all` — replace every occurrence (default: exactly one, an
    // ambiguity is an op error).
    let all = match args.get(3) {
        Some(v) if !v.is_undefined() && !v.is_null() => match v.as_object() {
            Some(obj) => {
                let a = obj.get(JsString::from("all"), ctx)?;
                if a.is_undefined() || a.is_null() {
                    false
                } else {
                    a.to_boolean()
                }
            }
            None => {
                return Err(JsNativeError::typ()
                    .with_message("editPrompt: opts must be an object ({ all?: boolean })")
                    .into());
            }
        },
        _ => false,
    };
    Ok(spawn_op(core, ctx, OpKind::PromptEdit { path, old, new, all }))
}

fn setup_remove_prompt(_t: &JsValue, args: &[JsValue], core: &SharedCore, ctx: &mut Context) -> JsResult<JsValue> {
    let path = super::string_arg(args, 0, "removePrompt", ctx)?;
    Ok(spawn_op(core, ctx, OpKind::PromptRemove { path }))
}

/// An optional string argument: `undefined`/`null` → `None`, anything
/// else its string form (empty allowed).
fn opt_string_arg(args: &[JsValue], index: usize, ctx: &mut Context) -> JsResult<Option<String>> {
    match args.get(index) {
        Some(v) if !v.is_undefined() && !v.is_null() => {
            Ok(Some(v.to_string(ctx)?.to_std_string_escaped()))
        }
        _ => Ok(None),
    }
}

/// File contents: any string, including empty — converted, never
/// required non-empty (`tm:fs`'s rule for `writeText`).
fn contents_arg(args: &[JsValue], index: usize, ctx: &mut Context) -> JsResult<String> {
    Ok(args
        .get(index)
        .cloned()
        .unwrap_or(JsValue::undefined())
        .to_string(ctx)?
        .to_std_string_escaped())
}
