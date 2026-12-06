//! `TmModuleLoader` — the per-run module loader.
//!
//! - `tm:*` specifiers resolve to the run's synthetic modules
//!   (`tm:ui`, `tm:audio`, `tm:fs`, `tm:db`, `tm:data`, `tm:agent`, and —
//!   on onboarding runs ONLY — `tm:setup`); an unknown `tm:` specifier is
//!   a load error naming the known set, and `tm:setup` in any other run
//!   kind is a load error saying so.
//! - Every other specifier resolves to a file under the agent sandbox
//!   root: `./`/`../`/`/`-relative specifiers against the referrer's
//!   path, bare specifiers against the root. Every resolution goes
//!   through `bash::resolve_under` — traversal escapes are load errors,
//!   not panics. The `.js` extension is optional; an extension-less
//!   specifier tries `.js` then `.ts`. A `.ts` module is emit-stripped
//!   (types deleted, imports verbatim) through the same tsr pass the
//!   entry module gets — see `js/ts.rs`.
//! - Reads happen synchronously on the worker thread via `std::fs`
//!   (module files are small; a run's loader only serves its own run).
//! - One `Module` per resolved path per run (cache), so module
//!   evaluation is per-run by construction: a fresh `Context` + loader
//!   per run means an imported module's top-level side effects re-run
//!   for every run that imports it. That is the contract.
//! - `import.meta` gets `path` (sandbox-relative) via `init_import_meta`.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use boa_engine::module::{Module, ModuleLoader, ModuleRequest, Referrer};
use boa_engine::object::JsObject;
use boa_engine::{Context, JsNativeError, JsResult, JsString, JsValue, Source};
use serde_json::Value;

use super::worker::SharedCore;

pub struct TmModuleLoader {
    /// The agent sandbox root (module files resolve under it).
    agent_dir: PathBuf,
    core: SharedCore,
    vars: serde_json::Map<String, Value>,
    run_id: String,
    /// Whether `tm:setup` resolves (onboarding runs only).
    setup: bool,
    /// One `Module` per resolved path (or `tm:` specifier) per run.
    cache: RefCell<HashMap<String, Module>>,
}

impl TmModuleLoader {
    pub fn new(
        agent_dir: PathBuf,
        core: SharedCore,
        vars: serde_json::Map<String, Value>,
        run_id: String,
        setup: bool,
    ) -> Self {
        Self {
            agent_dir,
            core,
            vars,
            run_id,
            setup,
            cache: RefCell::new(HashMap::new()),
        }
    }

    fn tm_module(&self, specifier: &str, ctx: &mut Context) -> JsResult<Module> {
        let module = match specifier {
            "tm:ui" => super::modules::ui::build(&self.core, ctx),
            "tm:audio" => super::modules::audio::build(&self.core, ctx),
            "tm:fs" => super::modules::fs::build(&self.core, ctx),
            "tm:db" => super::modules::db::build(&self.core, ctx),
            "tm:data" => {
                super::modules::data::build(&self.core, &self.vars, &self.run_id, ctx)
            }
            "tm:agent" => super::modules::agent::build(&self.core, ctx),
            // The install-touching surface belongs to the onboarding
            // script alone; elsewhere the specifier names itself.
            "tm:setup" if self.setup => super::modules::setup::build(&self.core, ctx),
            "tm:setup" => {
                return Err(JsNativeError::syntax()
                    .with_message(
                        "tm:setup is only available to the framework's onboarding script \
                         (onboarding.js) — it loads framework parts and edits prompt files",
                    )
                    .into());
            }
            other => {
                return Err(JsNativeError::syntax()
                    .with_message(format!(
                        "unknown tm: module \"{other}\" (known: tm:ui, tm:audio, tm:fs, tm:db, \
                         tm:data, tm:agent, tm:setup)"
                    ))
                    .into());
            }
        };
        Ok(module)
    }

    /// Resolve a non-`tm:` specifier to `(absolute path, virtual
    /// sandbox-rooted path)`. The `.js` extension is optional — an
    /// extension-less specifier tries `.js` then `.ts` (TypeScript
    /// siblings; `.ts` modules are emit-stripped below). An explicit
    /// extension is taken as written.
    fn resolve(
        &self,
        referrer: &Referrer,
        specifier: &str,
    ) -> Result<(PathBuf, String), String> {
        // Normalize the specifier: forward slashes, then candidate extensions.
        let spec = specifier.replace('\\', "/");
        let candidates: Vec<String> = if spec.ends_with(".json") || spec.ends_with(".ts") {
            vec![spec.clone()]
        } else if spec.ends_with(".js") {
            // A `.js` specifier is usually literal — but a `.ts` body's
            // `./util.ts` import EMITS as `./util.js` (tsr's
            // `rewriteRelativeImportExtensions`), so an explicit `.js`
            // falls back to the `.ts` sibling when no `.js` file exists.
            let with_ts = format!("{}.ts", &spec[..spec.len() - 3]);
            vec![spec.clone(), with_ts]
        } else {
            let with_js = {
                let mut s = spec.clone();
                s.push_str(".js");
                s
            };
            let with_ts = {
                let mut s = spec;
                s.push_str(".ts");
                s
            };
            vec![with_js, with_ts]
        };

        let joined = |spec: &str| -> String {
            if spec.starts_with("./") || spec.starts_with("../") || spec.starts_with('/') {
                // Relative to the referrer's directory (the entry module
                // and every parsed file module carry sandbox-rooted "/…"
                // paths, so the join stays inside the sandbox namespace).
                let base = referrer
                    .path()
                    .and_then(|p| p.parent().map(Path::to_path_buf))
                    .unwrap_or_else(|| PathBuf::from("/"));
                let base_str = base.to_string_lossy().replace('\\', "/");
                let base_str = base_str.trim_end_matches('/').to_string();
                lexical_join(&base_str, spec)
            } else {
                // Bare specifier: against the sandbox root.
                lexical_join("", spec)
            }
        };

        // Try the candidates in order; the first one that exists on disk
        // wins, and when none exists the first candidate is reported (the
        // containment check turns a miss into the load error).
        let mut fallback: Option<(PathBuf, String)> = None;
        for candidate in &candidates {
            let joined = joined(candidate);
            let abs = match crate::bash::resolve_under(&self.agent_dir, &joined) {
                Ok(abs) => abs,
                // Containment failure is the same for every candidate —
                // report it against the specifier as written.
                Err(e) => return Err(format!("import \"{specifier}\": {e}")),
            };
            if abs.is_file() {
                return Ok((abs, joined));
            }
            if fallback.is_none() {
                fallback = Some((abs, joined));
            }
        }
        fallback.ok_or_else(|| format!("import \"{specifier}\": module not found"))
    }
}

/// Join `spec` onto `base` lexically (both '/'-separated; base may be
/// empty for the root), collapsing `..` and `.`.
fn lexical_join(base: &str, spec: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for seg in base.split('/').filter(|s| !s.is_empty()) {
        parts.push(seg);
    }
    for seg in spec.split('/').filter(|s| !s.is_empty() && *s != ".") {
        if seg == ".." {
            parts.pop();
        } else {
            parts.push(seg);
        }
    }
    format!("/{}", parts.join("/"))
}

impl ModuleLoader for TmModuleLoader {
    async fn load_imported_module(
        self: Rc<Self>,
        referrer: Referrer,
        request: ModuleRequest,
        context: &RefCell<&mut Context>,
    ) -> JsResult<Module> {
        let specifier = request.specifier().to_std_string_escaped();
        let result = if specifier.starts_with("tm:") {
            // Same (referrer, specifier) must yield the same Module —
            // the per-run cache keys it.
            let cached = self.cache.borrow().get(&specifier).cloned();
            match cached {
                Some(m) => Ok(m),
                None => {
                    let m = self.tm_module(&specifier, &mut context.borrow_mut())?;
                    self.cache.borrow_mut().insert(specifier.clone(), m.clone());
                    Ok(m)
                }
            }
        } else {
            match self.resolve(&referrer, &specifier) {
                Ok((abs, virtual_path)) => {
                    let key = abs.to_string_lossy().to_string();
                    let cached = self.cache.borrow().get(&key).cloned();
                    match cached {
                        Some(m) => Ok(m),
                        None => {
                            let bytes = std::fs::read(&abs).map_err(|e| {
                                js_error_from(format!("import \"{specifier}\": {e}"))
                            })?;
                            // A TypeScript sibling is emit-stripped through
                            // the same one-pass check the entry module
                            // gets (`js/ts.rs`): its type annotations are
                            // deleted, its imports resolve against the
                            // sandbox, and type errors reject the import.
                            // The emitted JS is what boa parses; the
                            // per-run module cache keeps the emit to once
                            // per (run, module).
                            let source: Vec<u8> = if super::ts::is_ts_path(&virtual_path) {
                                let text = String::from_utf8_lossy(&bytes).into_owned();
                                let check = super::ts::check_and_emit(
                                    &text,
                                    &virtual_path,
                                    &self.agent_dir,
                                );
                                match check.emitted {
                                    Some(emitted) => emitted.js.into_bytes(),
                                    None => {
                                        return Err(js_error_from(format!(
                                            "import \"{specifier}\": {}",
                                            super::ts::render_failures(&check)
                                        )));
                                    }
                                }
                            } else {
                                bytes
                            };
                            let module = Module::parse(
                                Source::from_reader(
                                    source.as_slice(),
                                    Some(Path::new(&virtual_path)),
                                ),
                                None,
                                &mut context.borrow_mut(),
                            )?;
                            self.cache.borrow_mut().insert(key, module.clone());
                            Ok(module)
                        }
                    }
                }
                Err(e) => Err(js_error_from(e)),
            }
        };
        result
    }

    fn init_import_meta(
        self: Rc<Self>,
        import_meta: &JsObject,
        module: &Module,
        context: &mut Context,
    ) {
        // `import.meta.path` — sandbox-relative, forward slashes.
        if let Some(path) = module.path() {
            let rel = path.to_string_lossy().replace('\\', "/");
            let rel = rel.strip_prefix('/').unwrap_or(&rel).to_string();
            let _ = import_meta.set(
                JsString::from("path"),
                JsValue::from(JsString::from(rel)),
                false,
                context,
            );
        }
    }
}

fn js_error_from(message: String) -> boa_engine::JsError {
    JsNativeError::syntax().with_message(message).into()
}

