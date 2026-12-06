//! The framework's onboarding script — `onboarding.js`.
//!
//! A framework ships it as `base/agent_files/onboarding.js` (or `.ts`); the
//! base install lands it at the sandbox root and it starts right after:
//! once the framework is chosen, this one script handles all of the
//! onboarding — loading the optional parts (`tm:setup.load`) and writing
//! the prompt files that depend on the user's answers. Settings can start
//! it again later ("run setup again").
//!
//! It is an ordinary run (`RunKind::Onboarding`): `tm:ui`, `tm:fs`,
//! `tm:db`, `tm:data` and `tm:agent` behave as in any script. Two things
//! set it apart: it is always attached (setup is a UI concept — there is
//! no headless onboarding), and it is the only run that may import
//! `tm:setup` (`js/modules/setup.rs`), whose backing — the kept package,
//! the prompt store, the manifest's `preserve` globs, the installed
//! selection — this module assembles in [`prepare`].

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::json;
use tauri::State;

use crate::js::ops::{RunMode, SetupEnv};
use crate::package_import::installed_pkg_dir;
use crate::package_manifest::{self, Manifest};
use crate::schedule::RunStartView;
use crate::AppState;

/// The onboarding script's file name at the sandbox root, `.js` first.
const SCRIPT_NAMES: [&str; 2] = ["onboarding.js", "onboarding.ts"];

const NO_SCRIPT: &str =
    "The installed framework has no onboarding script (onboarding.js) — there is nothing to set up.";

/// The onboarding script in `dir`, if any (`.js` before `.ts`).
pub(crate) fn script_in(dir: &Path) -> Option<PathBuf> {
    SCRIPT_NAMES.iter().map(|n| dir.join(n)).find(|p| p.is_file())
}

/// Whether a framework package ships an onboarding script
/// (`base/agent_files/onboarding.js|.ts`).
pub(crate) fn has_setup_script(pkg_root: &Path) -> bool {
    script_in(&pkg_root.join("base").join("agent_files")).is_some()
}

/// Delete an installed onboarding script (both spellings). An update
/// whose package no longer ships one calls this: the old script would
/// keep running a flow the framework dropped.
pub(crate) fn remove_installed_scripts(agent_root: &Path) {
    for name in SCRIPT_NAMES {
        let _ = std::fs::remove_file(agent_root.join(name));
    }
}

/// Validate a package's onboarding script when it ships one. `Ok(false)`
/// for a package without a script; an invalid script (front-matter
/// grammar) is an error, so a broken one never reaches the install.
pub(crate) fn validate_package(pkg_root: &Path) -> Result<bool, String> {
    match script_in(&pkg_root.join("base").join("agent_files")) {
        Some(script) => validate_script(&script),
        None => Ok(false),
    }
}

fn validate_script(path: &Path) -> Result<bool, String> {
    let name = file_name(path);
    let content = std::fs::read_to_string(path).map_err(|e| format!("`{name}`: {e}"))?;
    let (parsed, diags) = crate::format::parse_onboarding(&content);
    match crate::schedule::parse_errors(&diags) {
        Some(e) => Err(format!("`base/agent_files/{name}`: {e}")),
        None if parsed.is_none() => Err(format!("`base/agent_files/{name}`: could not be parsed")),
        None => Ok(true),
    }
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default()
}

/// Everything an onboarding run starts from — what [`prepare`] assembles.
pub(crate) struct Prepared {
    pub title: String,
    pub body: String,
    pub entry_path: String,
    pub body_first_line: usize,
    pub setup: Arc<SetupEnv>,
}

/// Read the installed script and assemble its `tm:setup` backing. Pure
/// filesystem work (no run started): the Tauri command and the tests
/// share it.
///
/// `pkg_dir` is the installed framework's kept package
/// ([`installed_pkg_dir`]) — `load`/`unload` read part folders from it,
/// so a missing one is an error naming the fix rather than a run whose
/// parts list comes up empty.
pub(crate) fn prepare(agent_dir: &Path, data_dir: &Path, pkg_dir: &Path) -> Result<Prepared, String> {
    let script = script_in(agent_dir).ok_or_else(|| NO_SCRIPT.to_string())?;
    let name = file_name(&script);
    let content =
        std::fs::read_to_string(&script).map_err(|e| format!("`{name}`: {e}"))?;
    let (parsed, diags) = crate::format::parse_onboarding(&content);
    if let Some(e) = crate::schedule::parse_errors(&diags) {
        return Err(format!("onboarding script invalid: {e}"));
    }
    let parsed = parsed.ok_or("onboarding script parse failed")?;

    let record = package_manifest::read_installed_framework(data_dir)
        .ok_or_else(|| "No framework is installed — import one first.".to_string())?;
    if !pkg_dir.join("base").is_dir() {
        return Err(format!(
            "The package of `{}` is no longer available, so its parts cannot be loaded — \
             reinstall the framework to run its setup.",
            record.name
        ));
    }

    // The manifest beside the parts: its `preserve` globs rule
    // `load`/`unload` exactly like the install merge. One that no longer
    // parses still lets a script that only edits prompts run.
    let (preserve, framework) = match Manifest::from_pkg_root(pkg_dir) {
        Ok(mf) => (
            mf.preserve.clone(),
            json!({
                "id": mf.id,
                "name": mf.name,
                "version": mf.version,
                "description": mf.description,
            }),
        ),
        Err(_) => (
            Vec::new(),
            json!({
                "id": record.id,
                "name": record.name,
                "version": record.version,
                "description": record.description,
            }),
        ),
    };
    let setup = SetupEnv::new(
        pkg_dir.to_path_buf(),
        data_dir.join("prompts"),
        data_dir.to_path_buf(),
        preserve,
        framework,
    );
    // `loaded()` opens on what is installed: a re-run sees the selection
    // an earlier setup left and can change it.
    *setup.loaded.lock() = record.parts.clone();

    Ok(Prepared {
        title: parsed.title,
        body: parsed.body,
        entry_path: format!("/{name}"),
        body_first_line: crate::schedule::body_first_line_of(&content),
        setup: Arc::new(setup),
    })
}

/// Parse the installed onboarding script and start it as a
/// `RunKind::Onboarding` run context. Shared by the `start_setup_script`
/// command (the onboarding wizard's setup step, Settings' "run setup
/// again") — the engine layer refuses a headless start: like a screen,
/// setup is a UI concept.
#[allow(clippy::too_many_arguments)]
pub(crate) fn start(
    agent_dir: &Path,
    state_dir: &Path,
    data_dir: &Path,
    sched: &rusqlite::Connection,
    econ: &rusqlite::Connection,
    js: &crate::js::Runtime,
    mode: RunMode,
) -> Result<RunStartView, String> {
    if matches!(mode, RunMode::Headless) {
        return Err(
            "setup is a UI concept (always attached) — there is no headless onboarding to run"
                .into(),
        );
    }
    let prepared = prepare(agent_dir, data_dir, &installed_pkg_dir(data_dir))?;
    let now = crate::schedule::utc_now();
    let run_id = format!(
        "setup:{}{}",
        now.timestamp_micros(),
        rand::random::<u32>()
    );
    let vars = crate::schedule::build_run_context(sched, econ, agent_dir, state_dir, None);
    let view = RunStartView {
        run_id: run_id.clone(),
        title: prepared.title.clone(),
        kind: crate::js::ops::RunKind::Onboarding.as_str().to_string(),
    };
    js.start(crate::js::StartSpec {
        kind: crate::js::ops::RunKind::Onboarding,
        run_id,
        title: prepared.title,
        body: prepared.body,
        entry_path: prepared.entry_path,
        vars,
        mode,
        body_first_line: prepared.body_first_line,
        setup: Some(prepared.setup),
    })?;
    crate::schedule::log_activity(agent_dir, "onboarding", "start", &view.title);
    Ok(view)
}

/// Tauri command: start the installed framework's onboarding script. The
/// returned run id hosts a Stage like any other; the run settles on its
/// own (log-only — no occurrence, no actions) and the script's files
/// stay where it put them.
#[tauri::command]
pub async fn start_setup_script(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
) -> Result<RunStartView, String> {
    let agent_dir = state.agent_dir.clone();
    let state_dir = state.state_dir.clone();
    let data_dir = state.data_dir.clone();
    let js = state.js.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let sched = crate::schedule::open(&state_dir.join("schedule.db"))?;
        let econ = crate::schedule::open(&state_dir.join("economy.db"))?;
        start(
            &agent_dir,
            &state_dir,
            &data_dir,
            &sched,
            &econ,
            &js,
            RunMode::Attached(app),
        )
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Tauri command: whether the installed framework ships an onboarding
/// script — Settings offers "Run setup" only then, and the onboarding
/// wizard decides whether its setup step follows the install.
#[tauri::command]
pub fn setup_script_available(state: State<'_, AppState>) -> bool {
    script_in(&state.agent_dir).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::package_manifest::LoadedPart;
    use crate::js::Runtime;

    /// An installed framework: kept package with base + one part, the
    /// base files in the sandbox, the record, and the script.
    fn installed() -> (tempfile::TempDir, PathBuf, PathBuf, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        let agent = data.join("agent_data");
        let pkg = installed_pkg_dir(&data);
        let put = |root: &Path, rel: &str, text: &str| {
            let p = root.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, text).unwrap();
        };
        put(
            &pkg,
            "manifest.json",
            r#"{ "id": "fw", "name": "Framework", "description": "d", "version": "1.2.0",
                 "preserve": ["prompts/USER.md"] }"#,
        );
        put(&pkg, "base/agent_files/USER.md", "base user");
        put(&pkg, "base/agent_files/onboarding.js", "/*---\ntitle: Set up\n---*/\n");
        put(&pkg, "rules/agent_files/rules/hard.md", "hard");
        put(&pkg, "rules/prompts/rules/hard.md", "hard prompt");
        put(&agent, "USER.md", "my user file");
        std::fs::copy(pkg.join("base/agent_files/onboarding.js"), agent.join("onboarding.js"))
            .unwrap();
        package_manifest::write_installed_framework(
            &data,
            &package_manifest::installed_from_manifest(
                &Manifest::from_pkg_root(&pkg).unwrap(),
                "",
                &[LoadedPart {
                    part: "rules".into(),
                    filter: Some("agent_files/rules/*.md".into()),
                }],
            ),
        )
        .unwrap();
        (tmp, data, agent, pkg)
    }

    #[test]
    fn prepare_assembles_the_setup_backing() {
        let (_tmp, data, agent, pkg) = installed();
        let prepared = prepare(&agent, &data, &pkg).unwrap();
        assert_eq!(prepared.title, "Set up");
        assert_eq!(prepared.entry_path, "/onboarding.js");
        assert_eq!(prepared.body_first_line, 4);
        let setup = prepared.setup;
        assert_eq!(setup.package_dir, pkg);
        assert_eq!(setup.prompts_root, data.join("prompts"));
        assert_eq!(setup.preserve, vec!["prompts/USER.md".to_string()]);
        assert_eq!(setup.framework["id"], "fw");
        assert_eq!(setup.framework["version"], "1.2.0");
        // `loaded()` opens on the installed selection, canonical filters.
        assert_eq!(
            *setup.loaded.lock(),
            vec![LoadedPart {
                part: "rules".into(),
                filter: Some("agent_files/rules/*.md".into())
            }]
        );
    }

    #[test]
    fn prepare_refuses_what_cannot_run() {
        let (_tmp, data, agent, pkg) = installed();
        let expect_err = |r: Result<Prepared, String>| match r {
            Ok(_) => panic!("expected an error"),
            Err(e) => e,
        };

        // No script installed.
        std::fs::remove_file(agent.join("onboarding.js")).unwrap();
        let err = expect_err(prepare(&agent, &data, &pkg));
        assert!(err.contains("no onboarding script"), "{err}");

        // An invalid script (the routine grammar speaking).
        std::fs::write(
            agent.join("onboarding.ts"),
            "/*---\ntitle: Set up\nschedule: daily\n---*/\n",
        )
        .unwrap();
        let err = expect_err(prepare(&agent, &data, &pkg));
        assert!(err.contains("schedule"), "{err}");
        std::fs::write(agent.join("onboarding.ts"), "/*---\ntitle: Set up\n---*/\n").unwrap();
        assert_eq!(prepare(&agent, &data, &pkg).unwrap().entry_path, "/onboarding.ts");
        std::fs::remove_file(agent.join("onboarding.ts")).unwrap();

        // No installed framework.
        package_manifest::clear_installed_framework(&data);
        std::fs::copy(pkg.join("base/agent_files/onboarding.js"), agent.join("onboarding.js"))
            .unwrap();
        let err = expect_err(prepare(&agent, &data, &pkg));
        assert!(err.contains("No framework is installed"), "{err}");

        // The kept package is gone.
        package_manifest::write_installed_framework(
            &data,
            &package_manifest::installed_from_manifest(
                &Manifest::from_pkg_root(&pkg).unwrap(),
                "",
                &[],
            ),
        )
        .unwrap();
        let err = expect_err(prepare(&agent, &data, &data.join("nowhere")));
        assert!(err.contains("reinstall the framework"), "{err}");
    }

    #[test]
    fn package_checks() {
        let (_tmp, data, _agent, pkg) = installed();
        assert!(has_setup_script(&pkg));
        assert_eq!(validate_package(&pkg), Ok(true));
        assert!(!has_setup_script(&data));

        std::fs::write(
            pkg.join("base/agent_files/onboarding.js"),
            "/*---\ntitle: Set up\nschedule: daily\n---*/\n",
        )
        .unwrap();
        let err = validate_package(&pkg).unwrap_err();
        assert!(err.starts_with("`base/agent_files/onboarding.js`"), "{err}");
        assert!(err.contains("schedule"), "{err}");

        std::fs::remove_file(pkg.join("base/agent_files/onboarding.js")).unwrap();
        assert_eq!(validate_package(&pkg), Ok(false));

        std::fs::write(pkg.join("base/agent_files/onboarding.ts"), "no front matter").unwrap();
        let err = validate_package(&pkg).unwrap_err();
        assert!(err.contains("no front-matter"), "{err}");
    }

    /// A headless onboarding run is refused at the engine layer (tests
    /// drive the runtime core directly, see `js::tests`).
    #[test]
    fn start_refuses_headless() {
        let (_tmp, data, agent, _pkg) = installed();
        let state = data.join("state");
        crate::schedule::ensure_schema(&state.join("schedule.db")).unwrap();
        crate::economy::ensure_schema(&state.join("economy.db")).unwrap();
        let sched = crate::schedule::open(&state.join("schedule.db")).unwrap();
        let econ = crate::schedule::open(&state.join("economy.db")).unwrap();
        let rt = Runtime::new_headless(data.clone());
        let err = start(&agent, &state, &data, &sched, &econ, &rt, RunMode::Headless).unwrap_err();
        assert!(err.contains("no headless onboarding"), "{err}");
    }

    /// The whole `tm:setup` surface, end to end: an onboarding run (the
    /// runtime core driven headlessly — the UI-only refusal sits in
    /// [`start`], above this) loading and unloading parts, editing prompt
    /// files, and recording what it loaded. The script asserts as it goes
    /// and throws on the first mismatch; the run settles Success.
    #[test]
    fn onboarding_run_drives_tm_setup() {
        let (_tmp, data, agent, pkg) = installed();
        let _clock = crate::debug_time::lock_test_clock();
        let state = data.join("state");
        crate::schedule::ensure_schema(&state.join("schedule.db")).unwrap();
        crate::economy::ensure_schema(&state.join("economy.db")).unwrap();
        // A fresh install: base only, nothing loaded yet.
        package_manifest::write_installed_framework(
            &data,
            &package_manifest::installed_from_manifest(
                &Manifest::from_pkg_root(&pkg).unwrap(),
                "",
                &[],
            ),
        )
        .unwrap();
        // The part also ships a prompt the manifest preserves, and the
        // user has their own copy: theirs must win, and survive unloading.
        std::fs::create_dir_all(pkg.join("rules/prompts")).unwrap();
        std::fs::write(pkg.join("rules/prompts/USER.md"), "framework user prompt").unwrap();
        std::fs::create_dir_all(data.join("prompts")).unwrap();
        std::fs::write(data.join("prompts/USER.md"), "my user prompt").unwrap();

        let prepared = prepare(&agent, &data, &pkg).unwrap();
        let rt = Runtime::new_headless(data.clone());
        let body = r##"
import { exists, readText } from "tm:fs";
import {
  framework, parts, loaded, load, unload, listPrompts, readPrompt,
  writePrompt, appendPrompt, editPrompt, removePrompt,
} from "tm:setup";

const same = (got, want, what) => {
  const g = JSON.stringify(got), w = JSON.stringify(want);
  if (g !== w) throw new Error(`${what}: got ${g}, want ${w}`);
};
const refuses = async (fn, what) => {
  try { await fn(); } catch (e) { return String(e?.message ?? e); }
  throw new Error(`${what} should have rejected`);
};

if (framework.id !== "fw" || framework.name !== "Framework" || framework.version !== "1.2.0") {
  throw new Error("framework: " + JSON.stringify(framework));
}
same(await parts(), ["rules"], "parts");
same(await loaded(), [], "loaded at start");

// A whole part lands in both folders and is recorded.
same(await load("rules"), { prompts: 1, agentFiles: 1, preserved: 1 }, "load");
same(await readText("rules/hard.md"), "hard", "the agent file");
same(await readPrompt("rules/hard.md"), "hard prompt", "the prompt file");
// The manifest's `preserve` glob holds: the user's own file is untouched.
same(await readPrompt("USER.md"), "my user prompt", "the preserved prompt");
same(await loaded(), [{ part: "rules", filter: null }], "loaded after load");

// Loading again is idempotent — copied again, recorded once.
await load("rules");
same(await loaded(), [{ part: "rules", filter: null }], "loaded after a second load");

// Prompt files.
await writePrompt("profile.md", "# P\n");
await appendPrompt("profile.md", "a: 1\n");
same(await readPrompt("profile.md"), "# P\na: 1\n", "write + append");
{
  const e = await editPrompt("profile.md", "a: 1", "a: 2", { all: true });
  same(e, { path: "profile.md", replacements: 1, bytes: 9 }, "editPrompt");
}
same(await readPrompt("profile.md"), "# P\na: 2\n", "edited");
await writePrompt("nested/two.md", "x x\n");
same((await listPrompts("nested")).map((e) => e.path), ["nested/two.md"], "listPrompts(path)");
same(
  (await listPrompts()).map((e) => e.path),
  ["USER.md", "nested", "profile.md", "rules"],
  "listPrompts() — the root, dirs included",
);
// An ambiguous edit rejects; `{ all: true }` takes every occurrence.
if (!(await refuses(() => editPrompt("nested/two.md", "x", "y"), "an ambiguous edit"))
  .includes("2 places")) throw new Error("an ambiguous edit must say how many places");
{
  const e = await editPrompt("nested/two.md", "x", "y", { all: true });
  same(e, { path: "nested/two.md", replacements: 2, bytes: 4 }, "editPrompt all");
}
await refuses(() => editPrompt("nested/two.md", "zzz", "y"), "a missing oldString");
await removePrompt("nested");
await refuses(() => readPrompt("nested/two.md"), "reading a removed prompt");
await refuses(() => removePrompt("nested"), "removing what is gone");
await refuses(() => readPrompt("../framework.json"), "a traversal escape");

// Unload: what nothing else provides is deleted, the selection forgets
// the part, and the preserved file stays.
same(await unload("rules"), { prompts: 1, agentFiles: 1 }, "unload");
if (await exists("rules/hard.md")) throw new Error("unload left rules/hard.md behind");
same(await readPrompt("USER.md"), "my user prompt", "the preserved prompt after unload");
await refuses(() => readPrompt("rules/hard.md"), "reading an unloaded prompt");
same(await loaded(), [], "loaded after unload");
const msg = await refuses(() => unload("rules"), "unloading what is not loaded");
if (!msg.includes("is not loaded")) throw new Error("unload of an unloaded part: " + msg);

// A slice. The filter is destination-relative: `prompts/rules/*.md`
// takes the prompt and leaves the agent file; a bare `rules/*.md`
// matches both folders; a leading `./` is dropped.
same(await load("rules", "prompts/rules/*.md"), { prompts: 1, agentFiles: 0, preserved: 0 }, "a filtered load");
if (await exists("rules/hard.md")) throw new Error("the filter leaked into the sandbox");
same(await readPrompt("rules/hard.md"), "hard prompt", "the filtered prompt");
same(await loaded(), [{ part: "rules", filter: "prompts/rules/*.md" }], "a filtered load is recorded with its filter");
await load("rules", "./rules/*.md");
same(
  await loaded(),
  [
    { part: "rules", filter: "prompts/rules/*.md" },
    { part: "rules", filter: "rules/*.md" },
  ],
  "loads stack",
);
if (!(await exists("rules/hard.md"))) throw new Error("a bare filter should reach the sandbox");
// Unloading one slice restores what the other still provides.
await unload("rules", "prompts/rules/*.md");
same(await readPrompt("rules/hard.md"), "hard prompt", "the other slice still provides the prompt");
same(await loaded(), [{ part: "rules", filter: "rules/*.md" }], "after unloading a slice");

// The whole part covers every slice of it; `unload(part)` takes them all.
await load("rules", "prompts/rules/*.md");
await load("rules");
same(await loaded(), [{ part: "rules", filter: null }], "a whole load supersedes the slices");
await unload("rules");
same(await loaded(), [], "the end");

// What cannot be loaded names what can.
const missing = await refuses(() => load("nope"), "a part the package does not ship");
if (!missing.includes("available: rules")) throw new Error("load of a missing part: " + missing);
await refuses(() => load("base"), "loading the base");
await refuses(() => unload("rules", "rules/*.md"), "unloading a slice that is not loaded");
"##;
        let handle = rt
            .start(crate::js::StartSpec {
                kind: crate::js::ops::RunKind::Onboarding,
                run_id: "setup:test:1".to_string(),
                title: prepared.title.clone(),
                body: body.to_string(),
                entry_path: prepared.entry_path.clone(),
                vars: serde_json::Map::new(),
                mode: RunMode::Headless,
                body_first_line: prepared.body_first_line,
                setup: Some(prepared.setup.clone()),
            })
            .expect("start");
        let info = handle.join().expect("worker settled");
        assert_eq!(info.outcome, crate::js::SettleOutcome::Success, "{info:?}");

        // What the script left behind is what the install would record:
        // the user's preserved prompt, the profile it wrote, no part files.
        let prompts = data.join("prompts");
        assert_eq!(std::fs::read_to_string(prompts.join("USER.md")).unwrap(), "my user prompt");
        assert_eq!(std::fs::read_to_string(prompts.join("profile.md")).unwrap(), "# P\na: 2\n");
        assert!(!prompts.join("rules").join("hard.md").exists());
        assert!(!agent.join("rules/hard.md").exists());
        let record = package_manifest::read_installed_framework(&data).unwrap();
        assert!(record.parts.is_empty(), "{:?}", record.parts);
    }
}
