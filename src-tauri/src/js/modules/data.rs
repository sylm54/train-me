//! `tm:data` — engine-curated reads (§3.1). The engine DB schema stays
//! private — only these snapshots cross.
//!
//! ```ts
//! export const vars: Record<string, string | number | boolean>; // frozen run-context snapshot
//! export const runId: string;
//! export function points(days?: number): Promise<{ balance: number; series: { day: string; delta: number; balance: number }[] }>;
//! export function occurrences(container: string, opts?: { limit?: number }): Promise<{ day: string; status: string }[]>;
//! export function goalProgress(template: string, opts?: { days?: number }): Promise<{ day: string; count: number; target: number; unit: "count" | "minutes"; status: string }[]>;
//! export function chastity(): Promise<{ locked: boolean; lockedAt: string | null }>;
//! export function today(): Promise<{ day: string; balance: number; timeline: …; goals: …; tasks: … }>;
//! export function items(): Promise<Item[]>;
//! export function itemTypes(): Promise<ItemType[]>;
//! ```
//!
//! `items`/`itemTypes` read the typed item inventory (`inventory.rs`):
//! the user's items and the item types the framework declares in
//! `item_types.json` (children flattened onto their inherited tags and
//! metadata fields, the implicit `other` type included).
//!
//! `vars` is a frozen plain object baked into the run's synthetic module
//! at start (the same values `build_run_context` computed). `runId`
//! identifies the run for files/DBs the body creates — the only
//! idempotency tooling (bodies namespace their own outputs by it, e.g.
//! `out/<runId>.json`). The reads are ops (`js/ops.rs`); `goalProgress`
//! reads the `goal_days` ledger of a goal template (`tasks/*.js` with a
//! `goal:` block).

use boa_engine::module::{Module, SyntheticModuleInitializer};
use boa_engine::object::JsObject;
use boa_engine::object::IntegrityLevel;
use boa_engine::{Context, JsNativeError, JsResult, JsString, JsValue};
use serde_json::Value;

use super::super::ops::OpKind;
use super::super::worker::{js_str, SharedCore};
use super::ui::{method, spawn_op};
use super::CoreCapture;

pub const EXPORTS: &[&str] = &[
    "vars",
    "runId",
    "points",
    "occurrences",
    "goalProgress",
    "chastity",
    "today",
    "items",
    "itemTypes",
];

pub fn build(
    core: &SharedCore,
    vars: &serde_json::Map<String, Value>,
    run_id: &str,
    ctx: &mut Context,
) -> Module {
    // Plain data exports (`vars`, `runId`) are traceable captures; the
    // functions need the worker-core wrapper (`CoreCapture` — the same
    // untraced-capture contract as the other modules).
    let vars_obj = JsObject::with_object_proto(ctx.intrinsics());
    for (key, value) in vars {
        let js = JsValue::from_json(value, ctx).unwrap_or(JsValue::null());
        let _ = vars_obj.set(JsString::from(key.as_str()), js, false, ctx);
    }
    let _ = vars_obj.set_integrity_level(IntegrityLevel::Frozen, ctx);
    // The body-visible runId is the one-shot-output namespace (`out/<runId>.json`
    // is the documented pattern), so it must be FILENAME-SAFE: internal run ids
    // (occurrence/instance keys like `routines/x.js:ONDEMAND:…` or
    // `task:tpl:…`) carry `:` and `/`, which are illegal in Windows file names
    // and would make every `out/` write fail with os error 267. Internal
    // registries keep using the raw id; this export is the sanitized spelling.
    let safe_run_id: String = run_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let run_id_js = js_str(&safe_run_id);

    let names: Vec<JsString> = EXPORTS.iter().map(|s| JsString::from(*s)).collect();
    Module::synthetic(
        &names,
        SyntheticModuleInitializer::from_copy_closure_with_captures(
            |m, (core, vars_obj, run_id_js): &(CoreCapture, JsObject, JsValue), ctx| {
                m.set_export(&JsString::from("vars"), vars_obj.clone().into())?;
                m.set_export(&JsString::from("runId"), run_id_js.clone())?;
                m.set_export(&JsString::from("points"), method(&core.0, ctx, data_points))?;
                m.set_export(
                    &JsString::from("occurrences"),
                    method(&core.0, ctx, data_occurrences),
                )?;
                m.set_export(
                    &JsString::from("goalProgress"),
                    method(&core.0, ctx, data_goal_progress),
                )?;
                m.set_export(&JsString::from("chastity"), method(&core.0, ctx, data_chastity))?;
                m.set_export(&JsString::from("today"), method(&core.0, ctx, data_today))?;
                m.set_export(&JsString::from("items"), method(&core.0, ctx, data_items))?;
                m.set_export(&JsString::from("itemTypes"), method(&core.0, ctx, data_item_types))?;
                Ok(())
            },
            (CoreCapture(core.clone()), vars_obj, run_id_js),
        ),
        None,
        None,
        ctx,
    )
}

fn data_points(_t: &JsValue, args: &[JsValue], core: &SharedCore, ctx: &mut Context) -> JsResult<JsValue> {
    let days = number_opt(args, 0, "points", ctx)?;
    Ok(spawn_op(core, ctx, OpKind::DataPoints { days }))
}

fn data_occurrences(_t: &JsValue, args: &[JsValue], core: &SharedCore, ctx: &mut Context) -> JsResult<JsValue> {
    let container = super::string_arg(args, 0, "occurrences", ctx)?;
    let limit = match args.get(1) {
        Some(v) if !v.is_undefined() && !v.is_null() => match v.as_object() {
            Some(obj) => {
                let lim = obj.get(JsString::from("limit"), ctx)?;
                if lim.is_undefined() || lim.is_null() {
                    None
                } else {
                    let n = lim.to_number(ctx)?;
                    if !n.is_finite() || n < 1.0 {
                        return Err(JsNativeError::typ()
                            .with_message("occurrences: limit must be a positive number")
                            .into());
                    }
                    Some(n)
                }
            }
            None => {
                return Err(JsNativeError::typ()
                    .with_message("occurrences: opts must be an object ({ limit?: number })")
                    .into())
            }
        },
        _ => None,
    };
    Ok(spawn_op(
        core,
        ctx,
        OpKind::DataOccurrences { container, limit },
    ))
}

fn data_goal_progress(_t: &JsValue, args: &[JsValue], core: &SharedCore, ctx: &mut Context) -> JsResult<JsValue> {
    let template = super::string_arg(args, 0, "goalProgress", ctx)?;
    let days = match args.get(1) {
        Some(v) if !v.is_undefined() && !v.is_null() => match v.as_object() {
            Some(obj) => {
                let d = obj.get(JsString::from("days"), ctx)?;
                if d.is_undefined() || d.is_null() {
                    None
                } else {
                    let n = d.to_number(ctx)?;
                    if !n.is_finite() || n < 1.0 {
                        return Err(JsNativeError::typ()
                            .with_message("goalProgress: days must be a positive number")
                            .into());
                    }
                    Some(n)
                }
            }
            None => {
                return Err(JsNativeError::typ()
                    .with_message("goalProgress: opts must be an object ({ days?: number })")
                    .into())
            }
        },
        _ => None,
    };
    Ok(spawn_op(
        core,
        ctx,
        OpKind::DataGoalProgress { template, days },
    ))
}

fn data_chastity(_t: &JsValue, _args: &[JsValue], core: &SharedCore, ctx: &mut Context) -> JsResult<JsValue> {
    Ok(spawn_op(core, ctx, OpKind::DataChastity))
}

fn data_today(_t: &JsValue, _args: &[JsValue], core: &SharedCore, ctx: &mut Context) -> JsResult<JsValue> {
    Ok(spawn_op(core, ctx, OpKind::DataToday))
}

fn data_items(_t: &JsValue, _args: &[JsValue], core: &SharedCore, ctx: &mut Context) -> JsResult<JsValue> {
    Ok(spawn_op(core, ctx, OpKind::DataItems))
}

fn data_item_types(_t: &JsValue, _args: &[JsValue], core: &SharedCore, ctx: &mut Context) -> JsResult<JsValue> {
    Ok(spawn_op(core, ctx, OpKind::DataItemTypes))
}

/// An optional finite number argument (`points(days?)`).
fn number_opt(
    args: &[JsValue],
    index: usize,
    what: &str,
    ctx: &mut Context,
) -> JsResult<Option<f64>> {
    match args.get(index) {
        Some(v) if !v.is_undefined() && !v.is_null() => {
            let n = v.to_number(ctx)?;
            if !n.is_finite() || n < 1.0 {
                return Err(JsNativeError::typ()
                    .with_message(format!("{what}: expected a positive number"))
                    .into());
            }
            Ok(Some(n))
        }
        _ => Ok(None),
    }
}
