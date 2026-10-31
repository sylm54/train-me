//! `tm:agent` — wake + decide (§9.3).
//!
//! ```ts
//! export function wake(message: string): Promise<null>;
//! export function decide(req: DecisionRequest): Promise<Decision>;
//! ```
//!
//! `wake` routes through the same `AGENT_WAKE` hook the
//! `agent {message}` action uses (fire-and-forget queued agent turn);
//! when no agent runtime is bound (headless engine passes, tests) the
//! promise rejects with a clear message. `decide` is a cheap constrained
//! classifier over the provider layer (`agent/decide.rs`) — one
//! non-streaming completion, and a deterministic local fallback whenever
//! no model is available or anything fails, always marked
//! `source: "local", confidence: 0` so bodies can distrust it.

use boa_engine::{Context, JsResult, JsValue};

use super::super::ops::OpKind;
use super::super::worker::{props_to_json, SharedCore};
use super::ui::{method, spawn_op};

pub const EXPORTS: &[&str] = &["wake", "decide"];

pub fn build(core: &SharedCore, ctx: &mut Context) -> boa_engine::module::Module {
    super::synthetic_module(core, EXPORTS, build_export, ctx)
}

fn build_export(name: &str, core: &SharedCore, ctx: &mut Context) -> JsResult<JsValue> {
    match name {
        "wake" => Ok(method(core, ctx, agent_wake)),
        "decide" => Ok(method(core, ctx, agent_decide)),
        _ => Ok(JsValue::undefined()),
    }
}

fn agent_wake(_t: &JsValue, args: &[JsValue], core: &SharedCore, ctx: &mut Context) -> JsResult<JsValue> {
    let message = super::string_arg(args, 0, "wake", ctx)?;
    Ok(spawn_op(core, ctx, OpKind::AgentWake { message }))
}

fn agent_decide(_t: &JsValue, args: &[JsValue], core: &SharedCore, ctx: &mut Context) -> JsResult<JsValue> {
    let Some(req) = args.get(0) else {
        return Err(boa_engine::JsNativeError::typ()
            .with_message("decide: expected a DecisionRequest object")
            .into());
    };
    let req = props_to_json(req, ctx)?;
    if !req.is_object() {
        return Err(boa_engine::JsNativeError::typ()
            .with_message("decide: expected a DecisionRequest object")
            .into());
    }
    Ok(spawn_op(core, ctx, OpKind::AgentDecide { req }))
}
