//! The `tm:` module surfaces — importable virtual modules built per run
//! as synthetic modules whose initializers `set_export` native functions
//! (`src-tauri/src/js/modules/*`). The loader recognizes exactly the
//! bare specifiers `tm:ui`, `tm:audio`, `tm:fs`, `tm:db`, `tm:data`,
//! `tm:agent`, and — on onboarding runs only — `tm:setup`; anything else
//! is a load error naming the known set.

pub mod agent;
pub mod audio;
pub mod data;
pub mod db;
pub mod fs;
pub mod setup;
pub mod ui;

use boa_engine::module::SyntheticModuleInitializer;
use boa_engine::{JsResult, JsString};

use super::worker::SharedCore;

/// A traceable-capture wrapper around the worker core so synthetic
/// module initializers (which must capture `Trace` data) can hold it.
///
/// # SAFETY
///
/// The empty `custom_trace!` means the GC never traverses the core. Every
/// engine object the core holds was cloned out of the engine into plain
/// Rust structures — clones are rooted — so leaving them untraced cannot
/// free a live object (see `worker::native_fn`'s safety note).
pub(super) struct CoreCapture(pub SharedCore);

impl boa_engine::gc::Finalize for CoreCapture {}

unsafe impl boa_engine::gc::Trace for CoreCapture {
    boa_engine::gc::custom_trace!(this, _mark, {
        let _ = &this.0;
    });
}

/// Build a synthetic module exporting `name → build(core, ctx)`.
pub(super) fn synthetic_module<F>(
    core: &SharedCore,
    export_names: &'static [&'static str],
    build: F,
    ctx: &mut boa_engine::Context,
) -> boa_engine::module::Module
where
    F: Fn(&str, &SharedCore, &mut boa_engine::Context) -> JsResult<boa_engine::JsValue>
        + Copy
        + 'static,
{
    let names: Vec<JsString> = export_names.iter().map(|s| JsString::from(*s)).collect();
    let capture = CoreCapture(core.clone());
    boa_engine::module::Module::synthetic(
        &names,
        SyntheticModuleInitializer::from_copy_closure_with_captures(
            move |m, caps: &CoreCapture, ctx| {
                for name in export_names {
                    let value = build(name, &caps.0, ctx)?;
                    m.set_export(&JsString::from(*name), value)?;
                }
                Ok(())
            },
            capture,
        ),
        None,
        None,
        ctx,
    )
}

/// Extract a required string argument (`op` names the call in errors).
pub(super) fn string_arg(
    args: &[boa_engine::JsValue],
    index: usize,
    what: &str,
    ctx: &mut boa_engine::Context,
) -> JsResult<String> {
    let v = args.get(index).cloned().unwrap_or(boa_engine::JsValue::undefined());
    let s = v.to_string(ctx)?;
    let s = s.to_std_string_escaped();
    if s.is_empty() {
        return Err(boa_engine::JsNativeError::error()
            .with_message(format!("{what}: expected a non-empty string"))
            .into());
    }
    Ok(s)
}
