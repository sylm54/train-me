//! TypeScript bodies (`.ts`) — check + emit-strip through the embedded tsr
//! compiler (the Rust port of the TypeScript 7 native compiler, pinned
//! `=0.4.0`).
//!
//! One pass serves both surfaces ([`check_and_emit`]):
//!
//! - **validate_files** (every platform — pure Rust, no node/tsc): the
//!   syntactic + semantic diagnostics become report problems, with
//!   positions in the ORIGINAL body source (the checker reads the
//!   pre-emit text).
//! - **run start** (the js worker): a body with Error-category diagnostics
//!   fails the run with those diagnostics; a clean body is EMITTED — type
//!   annotations stripped — and boa parses and evaluates the emitted
//!   output verbatim.
//!
//! Erasure-only settings: `erasable_syntax_only` rejects every feature
//! that needs code lowering (enums, namespaces, class parameter
//! properties — TS1294), target/module are ESNext so nothing downlevels,
//! and `.ts` never parses JSX. The emit therefore only deletes; `import`/
//! `export` pass through verbatim, and imports used only in type positions
//! are elided (standard tsc behavior — the emitted output imports only
//! what it uses). `source_map` rides along so runtime rejections map back
//! to the author's lines ([`SourceMap`]).
//!
//! The host is [`AgentFs`]: sandbox-rooted virtual paths (`/routines/x.ts`)
//! over the real `agent_data/` tree, so a `.ts` body's relative imports
//! typecheck against the actual sibling files, plus the pinned standard
//! libraries from `tsr_bundled` and the app's own `tm.d.ts` (the seeded
//! authoring contract, compiled in byte-for-byte). Bodies typechecking
//! against `tm.d.ts` is the point of the feature: the type surface IS the
//! runtime surface, kept in lockstep by construction.
//!
//! DOM types are deliberately absent (`lib: ["esnext"]`): boa has no DOM,
//! so a body that compiles against `document` would only fail at runtime.
//! The validator catches it instead.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use tsr_arena::Counters;
use tsr_ast::Diagnostic;
use tsr_core::{CompilerOptions, ModuleKind, ScriptTarget, Tristate};
use tsr_embed::{EmitOnly, FileCache, ProgramOptions, Session};
use tsr_jsstring::JsString;
use tsr_vfs::{Entries, FileContent, FileInfo, FileSystem, SnapshotId};

use tsr_bundled::BundledFs;

/// The authoring contract, compiled in: bodies typecheck against the same
/// file the app seeds into `agent_data/docs/internal/tm.d.ts` — the type
/// surface can never drift from the documented one.
pub(crate) const TM_DTS: &str = include_str!("../../internal-docs/tm.d.ts");

/// Where the contract lives in the virtual namespace (its seeded location
/// under the sandbox root, so import errors against it read naturally).
const TM_DTS_PATH: &[u8] = b"/docs/internal/tm.d.ts";

/// tsc's `DiagnosticCategory` is an open i32; `1` is its stable Error
/// value. Everything else (warnings, messages, suggestions) travels as
/// `is_error: false` and renders as a warning in reports.
const CATEGORY_ERROR: i32 = 1;

/// A tsr diagnostic, rendered into body coordinates.
#[derive(Clone, Debug)]
pub(crate) struct TsDiag {
    /// 1-based line in the checked source (0 = program-level, no position).
    pub line: usize,
    /// 1-based column (0 = no position).
    pub col: usize,
    pub code: i32,
    pub is_error: bool,
    pub message: String,
}

impl TsDiag {
    /// `line L: [TSxxxx] message` — the runtime failure shape (no fix
    /// affordance there; the validator renders its own problems).
    pub fn render(&self) -> String {
        if self.line > 0 {
            format!("line {}: [TS{}] {}", self.line, self.code, self.message)
        } else {
            format!("[TS{}] {}", self.code, self.message)
        }
    }
}

/// The emit-strip result: what boa executes, plus the map that turns its
/// line numbers back into the author's.
pub(crate) struct Emitted {
    pub js: String,
    pub map: Option<SourceMap>,
}

/// Check + emit-strip, in one pass. `diags` carries every diagnostic
/// (errors and warnings alike); `emitted` is `Some` only when no
/// Error-category diagnostic was produced — the gate both callers apply.
pub(crate) struct TsCheck {
    pub diags: Vec<TsDiag>,
    pub emitted: Option<Emitted>,
}

/// One compiled standard library set: the full ES surface, no DOM.
fn compiler_options() -> CompilerOptions {
    CompilerOptions {
        strict: Tristate::TRUE,
        // No downleveling: ESNext in, ESNext out — the emit deletes type
        // syntax and nothing else (spike-verified: an annotated module body
        // emits with its `import`/`export` statements byte-identical).
        target: ScriptTarget::ESNEXT,
        module: ModuleKind::ESNEXT,
        lib: Some(vec![JsString::from_bytes(b"esnext".to_vec())]),
        skip_lib_check: Tristate::TRUE,
        // Reject every feature the emit would have to LOWER (enums,
        // namespaces, parameter properties — TS1294). Erasure only.
        erasable_syntax_only: Tristate::TRUE,
        // `.js` siblings resolve into the program (unchecked — check_js is
        // off by default), so a TS body importing a JS helper typechecks
        // against its inferred types.
        allow_js: Tristate::TRUE,
        // Runtime rejections map back to the author's lines through this.
        source_map: Tristate::TRUE,
        // A body importing its sibling as `./util.ts` keeps working: the
        // checker resolves the .ts file, and the EMIT rewrites the
        // specifier to `./util.js` — which the runtime loader resolves
        // back to `util.ts` when no `util.js` exists (js/loader.rs).
        rewrite_relative_import_extensions: Tristate::TRUE,
        single_threaded: Tristate::TRUE,
        ..Default::default()
    }
}

/// The check + emit-strip pass. `virtual_path` is the body's sandbox-rooted
/// path (`/routines/foo.ts`); `agent_dir` is the real sandbox root its
/// relative imports resolve against.
pub(crate) fn check_and_emit(body: &str, virtual_path: &str, agent_dir: &Path) -> TsCheck {
    let body_bytes = body.as_bytes();
    let mut host = AgentFs::new(agent_dir);
    host.inject(virtual_path.as_bytes().to_vec(), Arc::from(body_bytes));
    host.inject(TM_DTS_PATH.to_vec(), Arc::from(TM_DTS.as_bytes()));
    let fs: Arc<dyn FileSystem> = Arc::new(BundledFs::new(Arc::new(host)));

    let options = ProgramOptions {
        config: tsr_tsoptions::ParsedCommandLine::new(
            compiler_options(),
            vec![
                JsString::from_bytes(virtual_path.as_bytes().to_vec()),
                JsString::from_bytes(TM_DTS_PATH.to_vec()),
            ],
        ),
        host: fs,
        current_directory: JsString::from_bytes(b"/".to_vec()),
        default_library_path: JsString::from_bytes(tsr_bundled::LIB_PATH),
        skip_module_resolution: false,
        single_threaded: Tristate::UNKNOWN,
    };

    let mut cache = FileCache::new();
    let counters = Counters::new();
    // `load_live`: AgentFs is a live host (the OS-backed tree, stable for
    // the duration of this pass — nothing mutates the sandbox mid-check).
    // The session adopts the loaded program with a fresh checker identity.
    let program = match tsr_embed::Program::load_live(options, &mut cache, &counters) {
        Ok(p) => p,
        Err(e) => {
            return TsCheck {
                diags: vec![TsDiag {
                    line: 0,
                    col: 0,
                    code: 0,
                    is_error: true,
                    message: format!("typescript compiler failed to load the body: {e}"),
                }],
                emitted: None,
            };
        }
    };
    let session = Session::from_program(Arc::new(program), &counters);

    let body_path = virtual_path.as_bytes();
    let file = match session.program().file(body_path) {
        Some(f) => f,
        None => {
            session.retire();
            return TsCheck {
                diags: vec![TsDiag {
                    line: 0,
                    col: 0,
                    code: 0,
                    is_error: true,
                    message: "typescript compiler dropped the body from its program".to_string(),
                }],
                emitted: None,
            };
        }
    };

    // The three diagnostic sources, tsc-shaped: option verification,
    // syntactic (parse — a syntax error never reaches the checker), and
    // semantic + global through one checker operation.
    let mut diags: Vec<TsDiag> = session
        .program()
        .config_file_parsing_diagnostics()
        .iter()
        .map(|d| render_diag(d, body_bytes))
        .collect();
    let push_all = |list: &[Diagnostic], diags: &mut Vec<TsDiag>| {
        diags.extend(list.iter().map(|d| render_diag(d, body_bytes)));
    };
    match session.program().syntactic_diagnostics(Some(file)) {
        Ok(list) => push_all(&list, &mut diags),
        Err(e) => diags.push(TsDiag {
            line: 0,
            col: 0,
            code: 0,
            is_error: true,
            message: format!("typescript compiler failed on the body's syntax: {e}"),
        }),
    }
    let semantic = match session.operation() {
        Ok(mut op) => match session.program().semantic_diagnostics_with_checker(&mut op, file) {
            Ok(semantic) => {
                let global = op.get_global_diagnostics().unwrap_or_default();
                push_all(&global, &mut diags);
                semantic
            }
            // A failed checker query is a refusal, not a pass-through.
            Err(e) => {
                diags.push(TsDiag {
                    line: 0,
                    col: 0,
                    code: 0,
                    is_error: true,
                    message: format!("typescript checker failed on the body: {e}"),
                });
                Vec::new()
            }
        },
        Err(e) => {
            diags.push(TsDiag {
                line: 0,
                col: 0,
                code: 0,
                is_error: true,
                message: format!("typescript checker unavailable: {e:?}"),
            });
            Vec::new()
        }
    };
    push_all(&semantic, &mut diags);

    if diags.iter().any(|d| d.is_error) {
        session.retire();
        return TsCheck { diags, emitted: None };
    }

    let emitted = match session.emit(&tsr_embed::EmitOptions {
        target_source_files: Some(&[file]),
        emit_only: EmitOnly::Js,
        force_emit: false,
    }) {
        Ok(out) => {
            let js = out.files.iter().find(|f| f.name.as_bytes().ends_with(b".js"));
            let map = out
                .files
                .iter()
                .find(|f| f.name.as_bytes().ends_with(b".js.map"))
                .and_then(|f| SourceMap::from_json(&f.text));
            match (js, out.emit_skipped) {
                (Some(f), false) => Some(Emitted {
                    js: String::from_utf8_lossy(&f.text).into_owned(),
                    map,
                }),
                // No .js output (or the emit skipped itself): the emit gate
                // refused — surface its diagnostics, else a generic error.
                _ => {
                    let mut extra: Vec<TsDiag> =
                        out.diagnostics.iter().map(|d| render_diag(d, body_bytes)).collect();
                    if extra.is_empty() {
                        extra.push(TsDiag {
                            line: 0,
                            col: 0,
                            code: 0,
                            is_error: true,
                            message: "typescript compiler emitted no JavaScript for the body"
                                .to_string(),
                        });
                    }
                    for d in &mut extra {
                        d.is_error = true;
                    }
                    diags.extend(extra);
                    session.retire();
                    return TsCheck { diags, emitted: None };
                }
            }
        }
        Err(e) => {
            diags.push(TsDiag {
                line: 0,
                col: 0,
                code: 0,
                is_error: true,
                message: format!("typescript emit failed: {e}"),
            });
            session.retire();
            return TsCheck { diags, emitted: None };
        }
    };

    session.retire();
    TsCheck { diags, emitted }
}

/// Body-absolute coordinates for a tsr diagnostic (its `loc.pos()` is a
/// byte offset into whichever file produced it — offsets past the body's
/// length belong to another file and render without a position).
fn render_diag(d: &Diagnostic, body: &[u8]) -> TsDiag {
    let message = match d.message {
        Some(m) => {
            let mut text = m.text.to_string();
            for (i, arg) in d.message_args.iter().enumerate() {
                text = text
                    .replace(&format!("{{{i}}}"), &String::from_utf8_lossy(arg.as_bytes()));
            }
            text
        }
        None => String::from_utf8_lossy(d.message_text.as_bytes()).into_owned(),
    };
    let pos = d.loc.pos();
    let (line, col) = if pos >= 0 && (pos as usize) <= body.len() {
        let mut line = 1usize;
        let mut col = 1usize;
        for (i, b) in body.iter().enumerate() {
            if i as i64 >= pos {
                break;
            }
            if *b == b'\n' {
                line += 1;
                col = 1;
            } else {
                col += 1;
            }
        }
        (line, col)
    } else {
        (0, 0)
    };
    TsDiag {
        line,
        col,
        code: d.code,
        is_error: d.category == CATEGORY_ERROR,
        message,
    }
}

/// Render the failures of a refused check for a run/settle message (the
/// validator renders `TsDiag`s itself, with severities and fixes).
pub(crate) fn render_failures(check: &TsCheck) -> String {
    let failures: Vec<String> = check
        .diags
        .iter()
        .filter(|d| d.is_error)
        .map(TsDiag::render)
        .collect();
    if failures.is_empty() {
        "typescript check failed".to_string()
    } else {
        failures.join("; ")
    }
}

/// True when a file (sandbox-relative path or bare extension) is a
/// TypeScript body the runtime strips.
pub(crate) fn is_ts_path(path: &str) -> bool {
    path.to_ascii_lowercase().ends_with(".ts")
}

// ============================================================================
// Source map — emitted line → author line
// ============================================================================

/// The emitted `.js.map`, decoded just far enough to turn a boa rejection
/// in the EMITTED output back into a line of the ORIGINAL body.
///
/// VLQ mappings, per generated line: `(generated column, source line,
/// source column)` segments (source index dropped — the emit writes one
/// source, the body itself).
#[derive(Clone, Debug, Default)]
pub(crate) struct SourceMap {
    lines: Vec<Vec<[i64; 3]>>,
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn b64_value(c: u8) -> Option<i64> {
    B64.iter().position(|&b| b == c).map(|p| p as i64)
}

/// Decode one signed VLQ number; returns the value and the consumed length.
fn vlq_decode(input: &[u8]) -> Option<(i64, usize)> {
    let mut result = 0i64;
    let mut shift = 0u32;
    for (i, &c) in input.iter().enumerate() {
        let digit = b64_value(c)?;
        let cont = digit & 32 != 0;
        result |= (digit & 31) << shift;
        if !cont {
            let negate = result & 1 != 0;
            result >>= 1;
            return Some((if negate { -result } else { result }, i + 1));
        }
        shift += 5;
        if shift > 30 {
            return None;
        }
    }
    None // continuation bit at the end of input
}

impl SourceMap {
    pub(crate) fn from_json(bytes: &[u8]) -> Option<SourceMap> {
        let v: serde_json::Value = serde_json::from_slice(bytes).ok()?;
        let mappings = v.get("mappings")?.as_str()?;
        let mut lines: Vec<Vec<[i64; 3]>> = Vec::new();
        let mut src_line = 0i64;
        let mut src_col = 0i64;
        for gen_line in mappings.split(';') {
            let mut segments = Vec::new();
            let mut gen_col = 0i64;
            for seg in gen_line.split(',') {
                if seg.is_empty() {
                    continue;
                }
                let b = seg.as_bytes();
                let (dc, n) = vlq_decode(b)?;
                gen_col += dc;
                if n >= b.len() {
                    // 1-field segment: generated column only, no source.
                    segments.push([gen_col, -1, -1]);
                    continue;
                }
                // Fields after the generated column: source index, source
                // line, source column — all deltas against running state.
                // The index is skipped (the emit writes one source, the
                // body); the column still updates the running state.
                let (_didx, n2) = vlq_decode(&b[n..])?;
                let (dline, n3) = vlq_decode(&b[n + n2..])?;
                let (dcol, _n4) = vlq_decode(&b[n + n2 + n3..])?;
                src_line += dline;
                src_col += dcol;
                segments.push([gen_col, src_line, src_col]);
            }
            lines.push(segments);
        }
        Some(SourceMap { lines })
    }

    /// `(line, column)` in the author's source for a position in the
    /// emitted output; the column is 1-based to match boa's reporting.
    pub(crate) fn original_position(&self, gen_line: usize, gen_col: usize) -> Option<(usize, usize)> {
        let col = gen_col as i64;
        let mut scan = gen_line.min(self.lines.len());
        while scan >= 1 {
            if let Some(segments) = self.lines.get(scan - 1) {
                if let Some(seg) = segments
                    .iter()
                    .rev()
                    .find(|s| s[0] <= col)
                    .or_else(|| segments.first())
                {
                    if seg[1] >= 0 {
                        return Some((seg[1] as usize + 1, (seg[2] + 1).max(1) as usize));
                    }
                }
            }
            scan -= 1;
        }
        None
    }
}

// ============================================================================
// AgentFs — sandbox-rooted host over agent_data/
// ============================================================================

/// The `FileSystem` the checker/emit programs read through: virtual
/// sandbox-rooted paths (`/routines/x.ts`) over the real sandbox tree,
/// plus byte-exact injected entries (the body itself and `tm.d.ts`).
/// Wrapping in [`BundledFs`] (as the caller does) additionally serves the
/// pinned standard libraries under `bundled:///libs`.
struct AgentFs {
    root: PathBuf,
    injected: HashMap<Vec<u8>, Arc<[u8]>>,
    case_sensitive: bool,
}

impl AgentFs {
    fn new(root: &Path) -> Self {
        Self {
            root: root.to_path_buf(),
            injected: HashMap::new(),
            // The OS decides: Windows/macOS paths are case-insensitive.
            case_sensitive: !cfg!(windows),
        }
    }

    fn inject(&mut self, path: Vec<u8>, bytes: Arc<[u8]>) {
        self.injected.insert(path, bytes);
    }

    /// Virtual absolute path → real path under the sandbox root. Paths
    /// outside the `/…` namespace (bundled libs, odd relative probes)
    /// simply do not exist here.
    fn to_real(&self, path: &[u8]) -> Option<PathBuf> {
        let s = std::str::from_utf8(path).ok()?;
        let s = s.strip_prefix('/')?;
        Some(self.root.join(s))
    }
}

impl FileSystem for AgentFs {
    fn use_case_sensitive_file_names(&self) -> bool {
        self.case_sensitive
    }

    fn snapshot_id(&self) -> Option<SnapshotId> {
        // No snapshot identity: every program build re-reads. The host is
        // built per check, so there is nothing to invalidate.
        None
    }

    fn read_file(&self, path: &[u8]) -> Result<Option<FileContent>, tsr_vfs::Error> {
        if let Some(bytes) = self.injected.get(path) {
            return Ok(Some(FileContent::physical(bytes.clone())));
        }
        match self.to_real(path) {
            Some(real) => match std::fs::read(&real) {
                Ok(bytes) => Ok(Some(FileContent::physical(bytes))),
                // Missing / unreadable reads as absent — module resolution
                // probes many candidate paths per import.
                Err(_) => Ok(None),
            },
            None => Ok(None),
        }
    }

    fn stat(&self, path: &[u8]) -> Result<Option<FileInfo>, tsr_vfs::Error> {
        let name = path
            .rsplit(|&b| b == b'/')
            .next()
            .unwrap_or(path)
            .to_vec();
        let base = FileInfo::basic(false, 0);
        if self.injected.contains_key(path) {
            return Ok(Some(FileInfo {
                name: JsString::from_bytes(name),
                size: self.injected.get(path).map(|b| b.len() as u64).unwrap_or(0),
                ..base
            }));
        }
        let Some(real) = self.to_real(path) else {
            return Ok(None);
        };
        match std::fs::metadata(&real) {
            Ok(meta) => Ok(Some(FileInfo {
                directory: meta.is_dir(),
                size: meta.len(),
                name: JsString::from_bytes(name),
                ..FileInfo::basic(meta.is_dir(), meta.len())
            })),
            Err(_) => Ok(None),
        }
    }

    fn entries(&self, path: &[u8]) -> Result<Entries, tsr_vfs::Error> {
        let mut out = Entries::default();
        let prefix_needs_slash = !path.ends_with(b"/") && !path.is_empty();
        let dir_prefix = if path.is_empty() || path == b"/" {
            String::new()
        } else {
            format!(
                "{}{}",
                String::from_utf8_lossy(path),
                if prefix_needs_slash { "/" } else { "" }
            )
        };
        // Injected files surface as directory entries too (tm.d.ts).
        for injected in self.injected.keys() {
            let s = String::from_utf8_lossy(injected);
            if let Some(rest) = s.strip_prefix(&dir_prefix) {
                if !rest.is_empty() && !rest.contains('/') {
                    out.files.get_or_insert_with(Vec::new).push(JsString::from_bytes(injected.clone()));
                }
            }
        }
        let Some(real) = self.to_real(path) else {
            return Ok(out);
        };
        if let Ok(rd) = std::fs::read_dir(&real) {
            for entry in rd.flatten() {
                let name = entry.file_name();
                let name = name.to_string_lossy().replace('\\', "/");
                let is_dir = entry.metadata().map(|m| m.is_dir()).unwrap_or(false);
                let bytes = JsString::from_bytes(name.as_bytes().to_vec());
                if is_dir {
                    out.directories.get_or_insert_with(Vec::new).push(bytes);
                } else {
                    out.files.get_or_insert_with(Vec::new).push(bytes);
                }
            }
        }
        Ok(out)
    }

    fn realpath(&self, path: &[u8]) -> Result<JsString, tsr_vfs::Error> {
        // No symlinks in the sandbox namespace — identity.
        Ok(JsString::from_bytes(path.to_vec()))
    }
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_agent() -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let agent = tmp.path().join("agent_data");
        std::fs::create_dir_all(&agent).unwrap();
        (tmp, agent)
    }

    fn check(body: &str, agent: &Path) -> TsCheck {
        check_and_emit(body, "/routines/b.ts", agent)
    }

    #[test]
    fn clean_ts_body_emits_erased_js() {
        let (_tmp, agent) = tmp_agent();
        let body = "import { wait } from \"tm:ui\";\n\
                    interface Step { seconds: number }\n\
                    const step: Step = { seconds: 0.01 };\n\
                    await wait(step.seconds);\n";
        let check = check(body, &agent);
        assert!(
            check.diags.iter().all(|d| !d.is_error),
            "unexpected errors: {:?}",
            check.diags
        );
        let emitted = check.emitted.expect("clean body emits");
        assert!(
            !emitted.js.contains("interface") && !emitted.js.contains(": Step"),
            "types stripped from emit: {}",
            emitted.js
        );
        assert!(
            emitted.js.contains("import { wait } from \"tm:ui\";"),
            "module statement preserved verbatim: {}",
            emitted.js
        );
    }

    #[test]
    fn type_error_fails_and_names_the_line() {
        let (_tmp, agent) = tmp_agent();
        let body = "import { wait } from \"tm:ui\";\nconst n: number = \"x\";\nawait wait(n);\n";
        let check = check(body, &agent);
        assert!(check.emitted.is_none(), "type error must refuse the emit");
        let err = check.diags.iter().find(|d| d.is_error).expect("an error diag");
        assert_eq!(err.line, 2, "position is body-absolute: {:?}", check.diags);
        assert_eq!(err.code, 2322, "TS2322 string-not-assignable: {:?}", check.diags);
    }

    #[test]
    fn syntax_error_is_caught_by_the_syntactic_pass() {
        let (_tmp, agent) = tmp_agent();
        let body = "import { wait } from \"tm:ui\";\nconst x = ;\n";
        let check = check(body, &agent);
        assert!(check.emitted.is_none(), "syntax error must refuse the emit");
        let err = check.diags.iter().find(|d| d.is_error).expect("an error diag");
        assert_eq!(err.line, 2, "{:?}", check.diags);
    }

    #[test]
    fn lowering_features_are_rejected_by_erasable_syntax_only() {
        let (_tmp, agent) = tmp_agent();
        let body = "import { wait } from \"tm:ui\";\nenum M { A, B }\nawait wait(0.01);\n";
        let check = check(body, &agent);
        assert!(
            check.diags.iter().any(|d| d.is_error && d.code == 1294),
            "TS1294 erasableSyntaxOnly rejection: {:?}",
            check.diags
        );
        assert!(check.emitted.is_none(), "rejected body never emits");
    }

    #[test]
    fn warnings_and_position_reports() {
        // A clean body emits even though the pass collected (non-error)
        // diagnostics on other bodies; the error gate is the only blocker.
        let (_tmp, agent) = tmp_agent();
        let clean = check("import { wait } from \"tm:ui\";\nawait wait(0.01);\n", &agent);
        assert!(clean.emitted.is_some());
    }

    #[test]
    fn type_only_imports_are_elided() {
        let (_tmp, agent) = tmp_agent();
        let body = "import { wait } from \"tm:ui\";\n\
                    import type { WidgetProps } from \"tm:ui\";\n\
                    const p: WidgetProps = { type: \"text\", text: \"x\" };\n\
                    await wait(0.01);\n";
        let check = check(body, &agent);
        assert!(
            check.diags.iter().all(|d| !d.is_error),
            "tm.d.ts type imports resolve: {:?}",
            check.diags
        );
        let emitted = check.emitted.expect("emits");
        assert!(
            !emitted.js.contains("WidgetProps"),
            "type-only import elided: {}",
            emitted.js
        );
    }

    #[test]
    fn console_is_not_available() {
        let (_tmp, agent) = tmp_agent();
        let check = check("console.log(1);\n", &agent);
        assert!(
            check.diags.iter().any(|d| d.is_error && d.code == 2584),
            "no DOM lib: console is a type error: {:?}",
            check.diags
        );
    }

    #[test]
    fn sibling_ts_imports_typecheck() {
        let (_tmp, agent) = tmp_agent();
        std::fs::create_dir_all(agent.join("routines")).unwrap();
        std::fs::write(
            agent.join("routines/util.ts"),
            "export function twice(n: number): number {\n  return n * 2;\n}\n",
        )
        .unwrap();
        let body = "import { wait } from \"tm:ui\";\n\
                    import { twice } from \"./util\";\n\
                    await wait(twice(2) * 0.01);\n";
        let check = check_and_emit(body, "/routines/b.ts", &agent);
        assert!(
            check.diags.iter().all(|d| !d.is_error),
            "sibling .ts resolves and checks: {:?}",
            check.diags
        );
        let emitted = check.emitted.expect("emits");
        assert!(
            emitted.js.contains("import { twice } from \"./util\";"),
            "specifier preserved verbatim (the runtime loader appends .js/.ts): {}",
            emitted.js
        );
    }

    #[test]
    fn explicit_ts_sibling_import_is_rewritten_for_the_runtime() {
        let (_tmp, agent) = tmp_agent();
        std::fs::create_dir_all(agent.join("routines")).unwrap();
        std::fs::write(
            agent.join("routines/util.ts"),
            "export function twice(n: number): number {
  return n * 2;
}
",
        )
        .unwrap();
        let body = "import { wait } from \"tm:ui\";
                    import { twice } from \"./util.ts\";
                    await wait(twice(2) * 0.01);
";
        let check = check_and_emit(body, "/routines/b.ts", &agent);
        assert!(
            check.diags.iter().all(|d| !d.is_error),
            "the .ts-suffixed sibling import typechecks: {:?}",
            check.diags
        );
        let emitted = check.emitted.expect("emits");
        assert!(
            emitted.js.contains("import { twice } from \"./util.js\";"),
            "emit rewrites the .ts specifier to .js for the runtime loader: {}",
            emitted.js
        );
    }

    #[test]
    fn sibling_type_mismatch_is_reported() {
        let (_tmp, agent) = tmp_agent();
        std::fs::create_dir_all(agent.join("routines")).unwrap();
        std::fs::write(
            agent.join("routines/util.ts"),
            "export function twice(n: number): number {\n  return n * 2;\n}\n",
        )
        .unwrap();
        let body = "import { twice } from \"./util\";\ntwice(\"x\");\n";
        let check = check_and_emit(body, "/routines/b.ts", &agent);
        assert!(
            check.diags.iter().any(|d| d.is_error),
            "cross-file type error surfaces: {:?}",
            check.diags
        );
    }

    #[test]
    fn sourcemap_decodes_and_maps_shifted_lines() {
        // Hand-built map (tsc field order per segment: generated column,
        // source index, source line, source column):
        //   generated line 1 → source line 1 (col 0) and line 2 (col 2)
        //   generated line 2 → source line 4 (src_line carried +2 → 'E')
        let map = SourceMap::from_json(
            br#"{"version":3,"sources":["b.ts"],"mappings":"AAAA,EACA;AAEA"}"#,
        )
        .expect("decodes");
        assert_eq!(map.original_position(1, 0).map(|p| p.0), Some(1));
        assert_eq!(map.original_position(1, 2).map(|p| p.0), Some(2), "column picks the segment");
        assert_eq!(map.original_position(2, 0).map(|p| p.0), Some(4));
        // A generated line past the map falls back to the last mapped line.
        assert_eq!(map.original_position(9, 0).map(|p| p.0), Some(4));
    }

    #[test]
    fn is_ts_path_is_case_insensitive() {
        assert!(is_ts_path("/routines/X.TS"));
        assert!(is_ts_path("routines/x.ts"));
        assert!(!is_ts_path("routines/x.js"));
        assert!(!is_ts_path("routines/x.js.map"));
    }
}
