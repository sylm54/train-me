//! `tm:data` — engine-curated reads (the `vars`/`runId` core lands with
//! the runtime; the points/occurrences/chastity/today surfaces are later
//! phases). The engine DB schema stays private — only this snapshot
//! crosses.
//!
//! ```ts
//! export const vars: Record<string, string | number | boolean>;
//! export const runId: string;
//! ```
//!
//! `vars` is a frozen plain object baked into the run's synthetic
//! module at start (the same values `build_run_context` computed).
//! `runId` identifies the run for files/DBs the body creates (bodies
//! namespace their own outputs by it).

use boa_engine::module::{Module, SyntheticModuleInitializer};
use boa_engine::object::JsObject;
use boa_engine::object::IntegrityLevel;
use boa_engine::{Context, JsResult, JsString, JsValue};
use serde_json::Value;

use super::super::worker::SharedCore;

pub const EXPORTS: &[&str] = &["vars", "runId"];

pub fn build(
    _core: &SharedCore,
    vars: &serde_json::Map<String, Value>,
    run_id: &str,
    ctx: &mut Context,
) -> Module {
    // The frozen vars snapshot is plain data, so the exports are
    // traceable captures (unlike the native functions the other modules
    // set — those need the worker-core wrapper).
    let vars_obj = JsObject::with_object_proto(ctx.intrinsics());
    for (key, value) in vars {
        let js = JsValue::from_json(value, ctx).unwrap_or(JsValue::null());
        let _ = vars_obj.set(JsString::from(key.as_str()), js, false, ctx);
    }
    let _ = vars_obj.set_integrity_level(IntegrityLevel::Frozen, ctx);
    let run_id_js = super::super::worker::js_str(run_id);

    let names: Vec<JsString> = EXPORTS.iter().map(|s| JsString::from(*s)).collect();
    Module::synthetic(
        &names,
        SyntheticModuleInitializer::from_copy_closure_with_captures(
            |m, (vars_obj, run_id_js): &(JsObject, JsValue), _| {
                m.set_export(&JsString::from("vars"), vars_obj.clone().into())?;
                m.set_export(&JsString::from("runId"), run_id_js.clone())?;
                Ok(())
            },
            (vars_obj, run_id_js),
        ),
        None,
        None,
        ctx,
    )
}

#[allow(dead_code)]
fn type_check(_: &SharedCore, _: &mut Context) -> JsResult<JsValue> {
    Ok(JsValue::undefined())
}
