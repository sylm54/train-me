//! `tm:db` — SQLite on the body's own files, anywhere under the sandbox
//! root (§3.3).
//!
//! ```ts
//! export function open(path: string, opts?: { readonly?: boolean }): Promise<Database>;
//! export interface Database {
//!   query(sql: string, params?: unknown[]): Promise<Record<string, unknown>[]>;
//!   exec(sql: string, params?: unknown[]): Promise<{ changes: number }>;
//!   close(): Promise<null>;
//! }
//! ```
//!
//! `open` is an op: the dispatcher opens a rusqlite connection with
//! `journal_mode = DELETE` pinned (the bash `sqlite` builtin is Turso and
//! snapshots only the main file — one engine per file, DELETE is the
//! on-disk contract, §3.3) and pools it per run. `activity.db` opens
//! readonly-only; `docs/internal/**` refuses every open. The pool lives
//! and dies with the RUN (`ops::drop_run_dbs` on both run-end paths) —
//! a body that never calls `close` leaks nothing.

use boa_engine::object::JsObject;
use boa_engine::{Context, JsNativeError, JsResult, JsString, JsValue};
use serde_json::Value;

use super::super::ops::OpKind;
use super::super::worker::{native_fn, SharedCore};
use super::ui::method;

pub const EXPORTS: &[&str] = &["open"];

pub fn build(core: &SharedCore, ctx: &mut Context) -> boa_engine::module::Module {
    super::synthetic_module(core, EXPORTS, build_export, ctx)
}

fn build_export(name: &str, core: &SharedCore, ctx: &mut Context) -> JsResult<JsValue> {
    match name {
        "open" => Ok(method(core, ctx, db_open)),
        _ => Ok(JsValue::undefined()),
    }
}

fn db_open(_t: &JsValue, args: &[JsValue], core: &SharedCore, ctx: &mut Context) -> JsResult<JsValue> {
    let path = super::string_arg(args, 0, "open", ctx)?;
    let readonly = match args.get(1) {
        Some(v) if !v.is_undefined() && !v.is_null() => match v.as_object() {
            Some(obj) => {
                let flag = obj.get(JsString::from("readonly"), ctx)?;
                flag.as_boolean() == Some(true)
            }
            None => {
                return Err(JsNativeError::typ()
                    .with_message("open: opts must be an object ({ readonly?: boolean })")
                    .into())
            }
        },
        _ => false,
    };
    // The worker mints the handle id so the pooled connection and the
    // Database object agree without a round-trip through the op result.
    let handle = core.borrow_mut().next_db_id();
    Ok(super::ui::spawn_op(
        core,
        ctx,
        OpKind::DbOpen {
            path,
            readonly,
            handle,
        },
    ))
}

// ── The Database object ─────────────────────────────────────────────────────

/// Build the native `Database` object over a pooled handle. Like the
/// audio handle, the object is built worker-side when the open op
/// completes (`WorkerMsg::DbOpened`).
pub(crate) fn build_database(ctx: &mut Context, core: &SharedCore, id: &str) -> JsObject {
    let obj = JsObject::with_object_proto(ctx.intrinsics());
    obj.set(JsString::from("id"), super::super::worker::js_str(id), false, ctx)
        .expect("plain data property on a fresh object");

    obj.set(
        JsString::from("query"),
        {
            let core = core.clone();
            let id = id.to_string();
            method(&core, ctx, move |_t: &JsValue, args: &[JsValue], core: &SharedCore, ctx: &mut Context| {
                db_statement(args, core, ctx, &id, DbStatement::Query)
            })
        },
        false,
        ctx,
    )
    .expect("set query");

    obj.set(
        JsString::from("exec"),
        {
            let core = core.clone();
            let id = id.to_string();
            method(&core, ctx, move |_t: &JsValue, args: &[JsValue], core: &SharedCore, ctx: &mut Context| {
                db_statement(args, core, ctx, &id, DbStatement::Exec)
            })
        },
        false,
        ctx,
    )
    .expect("set exec");

    obj.set(
        JsString::from("close"),
        {
            let core = core.clone();
            let id = id.to_string();
            let g = move |_t: &JsValue, _args: &[JsValue], core: &SharedCore, ctx: &mut Context| {
                Ok(super::ui::spawn_op(core, ctx, OpKind::DbClose { handle: id.clone() }))
            };
            let close_fn: JsValue = native_fn(&core, g).to_js_function(ctx.realm()).into();
            close_fn
        },
        false,
        ctx,
    )
    .expect("set close");

    obj
}

enum DbStatement {
    Query,
    Exec,
}

fn db_statement(
    args: &[JsValue],
    core: &SharedCore,
    ctx: &mut Context,
    id: &str,
    which: DbStatement,
) -> JsResult<JsValue> {
    let sql = super::string_arg(args, 0, if matches!(which, DbStatement::Query) { "query" } else { "exec" }, ctx)?;
    let params = params_arg(args, ctx)?;
    let kind = match which {
        DbStatement::Query => OpKind::DbQuery {
            handle: id.to_string(),
            sql,
            params,
        },
        DbStatement::Exec => OpKind::DbExec {
            handle: id.to_string(),
            sql,
            params,
        },
    };
    Ok(super::ui::spawn_op(core, ctx, kind))
}

/// `params?: unknown[]` — an absent/nullish argument means no params;
/// anything else must be an array (converted through the JSON boundary).
fn params_arg(args: &[JsValue], ctx: &mut Context) -> JsResult<Vec<Value>> {
    match args.get(1) {
        None => Ok(Vec::new()),
        Some(v) if v.is_undefined() || v.is_null() => Ok(Vec::new()),
        Some(v) => match v.to_json(ctx)? {
            Some(Value::Array(items)) => Ok(items),
            Some(_) => Err(JsNativeError::typ()
                .with_message("params must be an array of scalars")
                .into()),
            None => Ok(Vec::new()),
        },
    }
}
