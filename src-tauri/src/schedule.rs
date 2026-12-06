//! v2 schedule engine (`<state_dir>/schedule.db`).
//!
//! The source of truth for "what was supposed to happen" — the occurrence
//! ledger from FORMAT.md §6. Nothing here trusts OS alarms: expected
//! occurrences (routine × cron fire, task instance) are materialized
//! idempotently, and [`reconcile`] resolves whatever lapsed whenever the
//! app is running. Background work (boot receivers, WorkManager nudges
//! — future) only reduces detection latency; running
//! [`reconcile_schedule`] on app open is what makes the engine correct.
//!
//! Layout:
//!
//!   - `occurrences`   — one row per expected routine run (id =
//!                       `routine:<path>:<due>` / ad-hoc ids for on-demand
//!                       starts), `pending → in_progress → completed |
//!                       failed | lapsed | lapsed-exempt`.
//!   - `goal_days`     — per-template daily counters for goal templates
//!                       (`tasks/*.js` with a `goal:` block;
//!                       `open → success | failed | exempt`), evaluated
//!                       lazily at day boundaries.
//!   - `task_instances`— assigned template instances with deadline,
//!                       escalation timeouts, and their fired markers.
//!
//! Actions are executed by [`execute_actions`], idempotently keyed by a
//! `source` prefix (occurrence/instance/goal id + action index) — the
//! economy ledger's UNIQUE(source) turns any double evaluation into a
//! no-op. Failure-side actions respect active exemptions (which also
//! protect streaks by resolving the day `exempt` instead of `failed`);
//! success-side actions always fire.

use std::path::{Path, PathBuf};

use rusqlite::Connection;
use serde::Serialize;
use tauri::{Emitter, State};

use crate::economy;
use crate::format::{self, Action};
use crate::AppState;

/// How far back reconcile looks for un-materialized cron fires / unevaluated
/// goal days. Anything older is treated as intentionally forgotten.
const LOOKBACK_SECS: i64 = 36 * 3600;
/// How far ahead occurrences are materialized (for the Today view).
const HORIZON_SECS: i64 = 24 * 3600;
/// Default completion window for scheduled routines without a `timeframe`.
const DEFAULT_WINDOW_SECS: i64 = 12 * 3600;

const SCHEMA_SQL: &str = "
PRAGMA journal_mode=WAL;
CREATE TABLE IF NOT EXISTS occurrences (
    id TEXT PRIMARY KEY,
    kind TEXT NOT NULL,
    container TEXT NOT NULL,
    due TEXT NOT NULL,
    window_end TEXT NOT NULL,
    status TEXT NOT NULL DEFAULT 'pending',
    created TEXT NOT NULL,
    started TEXT,
    resolved TEXT
);
CREATE INDEX IF NOT EXISTS idx_occ_container ON occurrences(container);
CREATE INDEX IF NOT EXISTS idx_occ_status ON occurrences(status);
CREATE TABLE IF NOT EXISTS goal_days (
    template TEXT NOT NULL,
    day TEXT NOT NULL,
    count INTEGER NOT NULL DEFAULT 0,
    status TEXT NOT NULL DEFAULT 'open',
    PRIMARY KEY (template, day)
);
CREATE TABLE IF NOT EXISTS task_instances (
    iid TEXT PRIMARY KEY,
    template TEXT NOT NULL,
    title TEXT NOT NULL,
    assigned TEXT NOT NULL,
    started TEXT,
    resolved TEXT,
    deadline TEXT,
    max_timeout TEXT,
    timeouts_json TEXT NOT NULL DEFAULT '[]',
    status TEXT NOT NULL DEFAULT 'assigned',
    fired_timeouts TEXT NOT NULL DEFAULT ''
);
CREATE TABLE IF NOT EXISTS containers (
    container TEXT PRIMARY KEY,
    hash TEXT NOT NULL,
    first_seen TEXT NOT NULL
);
";

pub fn ensure_schema(path: &Path) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let conn = Connection::open(path).map_err(|e| e.to_string())?;
    conn.execute_batch(SCHEMA_SQL).map_err(|e| e.to_string())?;
    // CREATE TABLE IF NOT EXISTS never upgrades a table that already
    // exists from an older build — add columns the current schema
    // expects when a pre-existing database lacks them (e.g. databases
    // from before the habits→goal-templates fold miss task_instances
    // `started`/`resolved`, which made every task start fail with
    // "task instance is no longer open").
    ensure_columns(&conn, "occurrences", &[("started", "TEXT"), ("resolved", "TEXT")])?;
    ensure_columns(
        &conn,
        "task_instances",
        &[("started", "TEXT"), ("resolved", "TEXT")],
    )?;
    Ok(())
}

/// Add `columns` (name, type) to `table` when the existing database's
/// version of the table lacks them. Cheap on every startup: one PRAGMA
/// read when nothing is missing.
fn ensure_columns(conn: &Connection, table: &str, columns: &[(&str, &str)]) -> Result<(), String> {
    let existing: Vec<String> = {
        let mut stmt = conn
            .prepare(&format!("PRAGMA table_info({table})"))
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], |r| r.get::<_, String>(1))
            .map_err(|e| e.to_string())?;
        rows.filter_map(Result::ok).collect()
    };
    for (name, ty) in columns {
        if !existing.iter().any(|c| c == name) {
            conn.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {name} {ty};"))
                .map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

/// Test-only eager variant of [`open`] (js runtime tests drive the
/// engine settle path directly).
#[cfg(test)]
pub(crate) fn test_open(db_path: &Path) -> Connection {
    open(db_path).expect("open engine db")
}

pub(crate) fn open(db_path: &Path) -> Result<Connection, String> {
    let conn = Connection::open(db_path).map_err(|e| e.to_string())?;
    conn.busy_timeout(std::time::Duration::from_secs(3))
        .map_err(|e| e.to_string())?;
    Ok(conn)
}

// ============================================================================
// Small helpers
// ============================================================================

pub(crate) fn utc_now() -> chrono::DateTime<chrono::Utc> {
    // Engine clock = wall clock + debug offset (always 0 in release).
    crate::debug_time::now()
}

fn ts(dt: chrono::DateTime<chrono::Utc>) -> String {
    economy::ts_at(dt)
}

fn parse_ts(s: &str) -> chrono::DateTime<chrono::Utc> {
    economy::parse_ts(s).unwrap_or_else(utc_now)
}

fn local_day(d: chrono::DateTime<chrono::Utc>) -> String {
    d.with_timezone(&chrono::Local)
        .date_naive()
        .format("%Y-%m-%d")
        .to_string()
}

/// Notify the user of an engine outcome. The Rust side must not touch
/// the notification plugin from new call graphs (linking its desktop
/// backend from anywhere beyond render_notify's existing calls exploded
/// the Windows test binary's imports — STATUS_ENTRYPOINT_NOT_FOUND), so
/// this emits an event and the frontend delivers the OS notification via
/// its existing `notifications.ts` wrapper.
fn notify(app: Option<&tauri::AppHandle>, title: &str, body: &str) {
    notify_kind(app, title, body, "notice")
}

/// Like [`notify`], but with an explicit `kind`. `alert` marks messages
/// that originate from a `notification` action — the frontend shows those
/// as a prominent fullscreen popup while the user is in the app (the
/// screen dims around the message) instead of a transient toast.
fn notify_kind(app: Option<&tauri::AppHandle>, title: &str, body: &str, kind: &str) {
    use tauri::Emitter;
    if let Some(app) = app {
        let _ = app.emit(
            "v2-notify",
            serde_json::json!({ "title": title, "body": body, "kind": kind }),
        );
    }
}

/// Write an activity-log entry directly (same schema the UI writes via
/// `activity_log_entry`; DELETE journal mode like activity_db.rs).
pub fn log_activity(agent_dir: &Path, feature: &str, action: &str, details: &str) {
    let path = agent_dir.join("activity.db");
    let Ok(conn) = Connection::open(&path) else { return };
    let _ = conn.execute(
        "CREATE TABLE IF NOT EXISTS activity (\
             id INTEGER PRIMARY KEY AUTOINCREMENT, ts TEXT NOT NULL, \
             feature TEXT NOT NULL, action TEXT NOT NULL, details TEXT NOT NULL DEFAULT '')",
        [],
    );
    let _ = conn.execute(
        "INSERT INTO activity (ts, feature, action, details) VALUES (?1, ?2, ?3, ?4)",
        rusqlite::params![economy::now_ts(), feature, action, details],
    );
}

/// List `dir/*.ext` files under the agent dir (non-recursive). Public for
/// the prerender scanner.
pub fn list_v2_files(agent_dir: &Path, dir: &str, exts: &[&str]) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(agent_dir.join(dir)) else {
        return out;
    };
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if !exts
            .iter()
            .any(|ext| name.to_ascii_lowercase().ends_with(ext))
        {
            continue;
        }
        let rel = format!("{dir}/{name}");
        if let Ok(content) = std::fs::read_to_string(entry.path()) {
            out.push((rel, content));
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// Resolve a template name to its file: `tasks/<name>.js` (the
/// conventional container) first, then `tasks/<name>.ts` (a TypeScript
/// template). Returns the sandbox-relative path that exists — the
/// `goal_days` key convention is exactly this rel string — and errors
/// naming the conventional path when neither exists.
pub fn resolve_template(agent_dir: &Path, template: &str) -> Result<(String, PathBuf), String> {
    let primary = format::template_to_path(template);
    let mut candidates = vec![primary.clone()];
    if let Some(stem) = primary.strip_suffix(".js") {
        candidates.push(format!("{stem}.ts"));
    }
    let mut last_rel = primary.clone();
    for rel in candidates {
        last_rel = rel.clone();
        let full = crate::bash::resolve_under(agent_dir, &rel)?;
        if full.is_file() {
            return Ok((rel, full));
        }
    }
    Err(format!("`{last_rel}` does not exist"))
}

// ============================================================================
// Action executor
// ============================================================================

/// The `origin` tag stamped on the wake chat's seed metadata when an
/// `agent` action fires (distinguishes these turns in the chat index from
/// `debug` and user chats).
pub const AGENT_ACTION_ORIGIN: &str = "agent-action";

/// The agent wake hook, registered by `agent::init` during app setup (see
/// [`register_agent_wake`]). The indirection is deliberate: a static call
/// from this module into the agent run loop (`enqueue_seed` → providers →
/// HTTP stack) changes the Windows test binary's import table and it stops
/// loading with STATUS_ENTRYPOINT_NOT_FOUND — the same constraint that
/// keeps [`notify`] emitting an event instead of calling the notification
/// plugin. In the app the hook is always present before any reconcile can
/// run (setup registers it before `spawn_reconcile`); unit tests leave it
/// unset, so the action degrades to a log line.
type AgentWakeFn = fn(&str);
static AGENT_WAKE: std::sync::OnceLock<AgentWakeFn> = std::sync::OnceLock::new();

/// Bind the `agent`-action wake. Called once from `agent::init` (setup),
/// before any command or reconcile can fire.
pub fn register_agent_wake(wake: AgentWakeFn) {
    let _ = AGENT_WAKE.set(wake);
}

/// The `tm:agent` wake (`tm.agent.wake(message)`) — the same queue the
/// `agent {message}` action uses. Errors when no agent runtime is bound
/// (headless engine passes, unit tests); the body's promise rejects with
/// this message.
pub fn wake_agent(message: &str) -> Result<(), String> {
    match AGENT_WAKE.get() {
        Some(wake) => {
            wake(message);
            Ok(())
        }
        None => Err("agent runtime not initialised — wake is unavailable here".into()),
    }
}

/// Execute a list of actions idempotently. `source_prefix` must be unique
/// per triggering event (occurrence / instance / purchase id) — each
/// action's source is `<prefix>:<index>`, and the economy ledger's
/// UNIQUE(source) makes re-execution a no-op. Returns human-readable log
/// lines (one per action) for the UI and the reconcile report.
pub fn execute_actions(
    econ: &Connection,
    sched: &Connection,
    app: Option<&tauri::AppHandle>,
    agent_dir: &Path,
    actions: &[Action],
    source_prefix: &str,
) -> Vec<String> {
    actions
        .iter()
        .enumerate()
        .map(|(i, a)| {
            let source = format!("{source_prefix}:{i}");
            execute_action(econ, sched, app, agent_dir, a, &source)
        })
        .collect()
}

fn execute_action(
    econ: &Connection,
    sched: &Connection,
    app: Option<&tauri::AppHandle>,
    agent_dir: &Path,
    action: &Action,
    source: &str,
) -> String {
    match action {
        Action::Points { delta } => match economy::apply_points(econ, *delta, "scheduled action", source) {
            Ok(Some(bal)) => format!("points {delta:+} (balance {bal})"),
            Ok(None) => "points (already applied)".to_string(),
            Err(e) => format!("points failed: {e}"),
        },
        Action::Task { template } => match assign_task_instance(sched, agent_dir, template, source) {
            Ok((_, title)) => format!("task assigned: {title}"),
            Err(e) => format!("task assignment failed: {e}"),
        },
        Action::Script { src } => {
            // Queue the script (Today's "Queued for you" list + top prerender
            // priority) and tell the frontend to auto-play it as a jingle when
            // the user is in the app — the audio companion to the notification.
            // The frontend gates on focus/interactivity and dismisses the
            // pending row itself once playback completes.
            match economy::queue_pending(econ, "script", src) {
                Ok(id) => {
                    notify(app, "Script queued", src);
                    if let Some(app) = app {
                        use tauri::Emitter;
                        let _ = app.emit("v2-autoplay", serde_json::json!({ "src": src, "id": id }));
                    }
                }
                Err(_) => notify(app, "Script queued", src),
            }
            format!("script queued: {src}")
        }
        Action::Notification { text } => {
            notify_kind(app, "Notice", text, "alert");
            format!("notified: {text}")
        }
        Action::Agent { message } => {
            // Wake the agent (opt-in self-alerting): the message becomes an
            // invocation note in the working chat and a FIFO turn is queued
            // (single-flight — the runner serializes turns app-wide). The
            // hook enqueues and DETACHES (spawn on the async runtime), so
            // reconcile never waits on a model turn. Exactly-once is
            // inherited from the caller — failure/timeout actions only run
            // after the triggering occurrence/instance/day was marked in the
            // ledger (mark-before-fire), so a re-reconcile never reaches
            // this arm a second time for the same event.
            match AGENT_WAKE.get() {
                Some(wake) => {
                    wake(message);
                    format!("agent wake queued: {message}")
                }
                // Hook unbound — only possible outside the app (unit tests).
                None => {
                    let e = "agent runtime not initialised";
                    log::warn!("[schedule] agent action skipped: {e}");
                    format!("agent wake skipped: {e}")
                }
            }
        }
        Action::Exemption {
            duration_secs,
            scope,
        } => {
            let until = ts(utc_now() + chrono::Duration::seconds(*duration_secs as i64));
            match economy::grant_exemption(econ, &scope_label(scope), &until) {
                Ok(()) => format!("exemption granted: {} until {until}", scope_label(scope)),
                Err(e) => format!("exemption failed: {e}"),
            }
        }
        Action::Js { src } => {
            // Start the program fire-and-forget (like `Action::Agent`'s
            // detach): the run context owns itself on its worker thread;
            // reconcile never waits on it. Exactly-once is inherited from
            // the caller (mark-before-fire, same ledger rule).
            match app {
                Some(app) => {
                    use tauri::Manager;
                    let state = app.state::<AppState>();
                    let js = state.js.clone();
                    let mode = crate::js::ops::RunMode::Attached(app.clone());
                    match start_program(&state.agent_dir, &state.state_dir, sched, econ, &js, mode, src)
                    {
                        Ok(view) => format!("program started: {src} ({})", view.run_id),
                        Err(e) => format!("program failed to start: {e}"),
                    }
                }
                // No app runtime (unit tests; the headless cold path gets
                // its own runtime wiring in the headless phase).
                None => {
                    let e = "no app runtime — programs cannot start here";
                    log::warn!("[schedule] js action skipped: {e}");
                    format!("program skipped: {e}")
                }
            }
        }
        Action::Roulette { outcomes } => {
            let total: u64 = outcomes.iter().map(|o| o.weight).sum();
            let mut pick = deterministic_u64(source) % total.max(1);
            let chosen = outcomes
                .iter()
                .find(|o| {
                    if pick < o.weight {
                        true
                    } else {
                        pick -= o.weight;
                        false
                    }
                })
                .unwrap_or(&outcomes[0]);
            let inner = execute_action(econ, sched, app, agent_dir, &chosen.action, source);
            format!("roulette → {inner}")
        }
    }
}

fn scope_label(scope: &format::Scope) -> String {
    match scope {
        format::Scope::Routines => "routines".to_string(),
        format::Scope::Tasks => "tasks".to_string(),
        format::Scope::All => "all".to_string(),
    }
}

/// Stable pseudo-random u64 from a source key — roulette draws are
/// deterministic per source, so a re-evaluation can never re-roll.
fn deterministic_u64(source: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    source.hash(&mut h);
    h.finish()
}

/// Create a task instance from a template (used by `task` actions and the
/// chat's task embeds). Returns `(iid, title)`.
pub fn assign_task_instance(
    sched: &Connection,
    agent_dir: &Path,
    template: &str,
    source: &str,
) -> Result<(String, String), String> {
    let (rel, full) = resolve_template(agent_dir, template)?;
    let content = std::fs::read_to_string(&full).map_err(|e| format!("`{rel}`: {e}"))?;
    let (task, diags) = format::parse_task(&content);
    let errors: Vec<String> = diags
        .iter()
        .filter(|d| d.severity == format::Severity::Error)
        .map(|d| d.message.clone())
        .collect();
    if !errors.is_empty() {
        return Err(format!("template `{rel}` invalid: {}", errors.join("; ")));
    }
    let task = task.ok_or("template parse failed")?;
    let now = utc_now();
    let iid = format!("task:{template}:{}", deterministic_u64(source));
    let deadline = task
        .timeframe_secs
        .map(|s| ts(now + chrono::Duration::seconds(s as i64)));
    let max_timeout = task
        .max_timeout_secs
        .map(|s| ts(now + chrono::Duration::seconds(s as i64)));
    let timeouts_json = serde_json::to_string(&task.timeouts).map_err(|e| e.to_string())?;
    sched
        .execute(
            "INSERT OR IGNORE INTO task_instances \
             (iid, template, title, assigned, deadline, max_timeout, timeouts_json) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            rusqlite::params![iid, template, task.title, ts(now), deadline, max_timeout, timeouts_json],
        )
        .map_err(|e| e.to_string())?;
    Ok((iid, task.title))
}

/// A task instance reference for the chat's task embeds: the instance id a
/// session can be opened with, plus the task's display title.
#[derive(Serialize)]
pub struct TaskInstanceRef {
    /// Null until an instance is assigned (the read-only lookup parses the
    /// template for its title without creating anything).
    pub iid: Option<String>,
    pub title: String,
}

/// Resolve a task template (as embedded in a chat message) to an open task
/// instance, assigning a fresh one when none is open and `assign` is set.
/// With `assign = false` this is a read-only lookup: the embed card uses it
/// to show the task's real title before anything is started.
#[tauri::command]
pub async fn v2_resolve_task_instance(
    template: String,
    assign: bool,
    state: State<'_, AppState>,
) -> Result<TaskInstanceRef, String> {
    let agent_dir = state.agent_dir.clone();
    let state_dir = state.state_dir.clone();
    tauri::async_runtime::spawn_blocking(move || {
        resolve_task_instance_inner(&agent_dir, &state_dir, &template, assign)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Core of `v2_resolve_task_instance`. The embedded href may arrive as
/// `tasks/name.js`, `name.js`, or a bare `name` — all normalize to the
/// template name the instances table stores (what `task` actions carry).
fn resolve_task_instance_inner(
    agent_dir: &Path,
    state_dir: &Path,
    template: &str,
    assign: bool,
) -> Result<TaskInstanceRef, String> {
    let sched = open(&state_dir.join("schedule.db"))?;

    let raw = template.trim();
    let normalized = raw
        .trim_start_matches("./")
        .trim_start_matches("tasks/")
        .trim_end_matches(".js");
    let normalized = normalized.trim();
    // Match both forms: instances store whatever the `task` action carried,
    // which is usually the bare name but may be a path.
    let normalized = if normalized.is_empty() { raw } else { normalized };

    if let Ok((iid, title)) = sched.query_row(
        "SELECT iid, title FROM task_instances \
         WHERE template IN (?1, ?2) AND status IN ('assigned', 'in_progress') \
         ORDER BY assigned ASC LIMIT 1",
        rusqlite::params![normalized, raw],
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
    ) {
        return Ok(TaskInstanceRef {
            iid: Some(iid),
            title,
        });
    }

    if assign {
        // A per-call source: re-using a constant would make the deterministic
        // instance id collide with a completed earlier one, so a second run
        // of the same embed could never start. Mirrors `task` actions, where
        // each triggering event is its own source.
        let source = format!("chat:{}", utc_now().timestamp_millis());
        let (iid, title) = assign_task_instance(&sched, agent_dir, normalized, &source)?;
        return Ok(TaskInstanceRef {
            iid: Some(iid),
            title,
        });
    }

    // Read-only: parse the template for its display title, creating nothing.
    let (rel, full) = resolve_template(agent_dir, normalized)?;
    let content = std::fs::read_to_string(&full).map_err(|e| format!("`{rel}`: {e}"))?;
    let (task, _) = format::parse_task(&content);
    let title = task
        .map(|t| t.title)
        .unwrap_or_else(|| normalized.to_string());
    Ok(TaskInstanceRef {
        iid: None,
        title,
    })
}

// ============================================================================
// Reconciliation (the correctness core — see module docs)
// ============================================================================

#[derive(Serialize, Clone, Debug, Default)]
pub struct ReconcileReport {
    pub materialized: usize,
    pub lapsed: usize,
    pub goal_days_evaluated: usize,
    pub tasks_failed: usize,
    pub actions_fired: usize,
    pub lines: Vec<String>,
}

/// When `rel`'s content was first seen. A routine the agent just wrote (or
/// edited) must not be punished for windows that closed before the content
/// existed, so reconcile only materializes fires from `first_seen` onward.
/// Re-seeing unchanged content (app restarts) keeps the original timestamp,
/// so genuinely missed windows still lapse. The content hash makes an edit
/// count as "new" — a rewritten schedule gets a fresh start too.
fn touch_container(
    sched: &Connection,
    rel: &str,
    content: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> chrono::DateTime<chrono::Utc> {
    let hash = crate::manifest::hash_bytes(content.as_bytes());
    let known: Option<String> = sched
        .query_row("SELECT hash FROM containers WHERE container = ?1", [rel], |r| r.get(0))
        .ok();
    if known.as_deref() != Some(hash.as_str()) {
        let _ = sched.execute(
            "INSERT INTO containers (container, hash, first_seen) VALUES (?1, ?2, ?3) \
             ON CONFLICT(container) DO UPDATE SET hash = ?2, first_seen = ?3",
            rusqlite::params![rel, hash, ts(now)],
        );
        return now;
    }
    sched
        .query_row("SELECT first_seen FROM containers WHERE container = ?1", [rel], |r| {
            r.get(0)
        })
        .ok()
        .and_then(|s: String| economy::parse_ts(&s))
        .unwrap_or(now)
}

pub fn reconcile_blocking(
    agent_dir: &Path,
    state_dir: &Path,
    app: Option<&tauri::AppHandle>,
) -> ReconcileReport {
    let mut report = ReconcileReport::default();
    let Ok(sched) = open(&state_dir.join("schedule.db")) else {
        report.lines.push("could not open schedule.db".into());
        return report;
    };
    let Ok(econ) = open(&state_dir.join("economy.db")) else {
        report.lines.push("could not open economy.db".into());
        return report;
    };
    let now = utc_now();

    // ── Routines: materialize expected occurrences, resolve lapses ──────
    for (rel, content) in list_v2_files(agent_dir, "routines", &[".js", ".ts"]) {
        let (Some(routine), _) = format::parse_routine(&content) else {
            continue;
        };
        let Some(schedule_expr) = routine.schedule.clone() else {
            continue;
        };

        // Materialize fires in [max(lookback, first_seen), now + horizon].
        // The success window is the routine's `timeframe` (or the default).
        let window_secs = routine
            .timeframe_secs
            .map_or(DEFAULT_WINDOW_SECS, |s| s as i64);
        {
            let first_seen = touch_container(&sched, &rel, &content, now);
            let from = std::cmp::max(now - chrono::Duration::seconds(LOOKBACK_SECS), first_seen);
            let to = now + chrono::Duration::seconds(HORIZON_SECS);
            if let Ok(fires) = cron_fires_between(&schedule_expr, from, to) {
                for due in fires {
                    let id = format!("routine:{rel}:{}", ts(due));
                    let window_end = ts(due + chrono::Duration::seconds(window_secs));
                    let created = sched
                        .execute(
                            "INSERT OR IGNORE INTO occurrences \
                             (id, kind, container, due, window_end, status, created) \
                             VALUES (?1, 'routine', ?2, ?3, ?4, 'pending', ?5)",
                            rusqlite::params![id, rel, ts(due), window_end, ts(now)],
                        )
                        .unwrap_or(0);
                    report.materialized += created;
                }
            }
        }

        // Resolve lapsed pending/in-progress occurrences (window passed).
        let lapse = resolve_lapsed_routine(&sched, &econ, app, agent_dir, &rel, &content, now);
        report.lapsed += lapse.0;
        report.actions_fired += lapse.1;
        report.lines.extend(lapse.2);
    }

    // ── Goal templates: ensure today's row, evaluate past days ──────────
    // Goal templates are `tasks/*` (`.js` or `.ts`) with a `goal:` block;
    // the day row is keyed by the resolved template path
    // (`tasks/<name>.js` or `.ts`).
    let today = local_day(now);
    let goals: Vec<(String, format::TaskTemplate)> = list_v2_files(agent_dir, "tasks", &[".js", ".ts"])
        .into_iter()
        .filter_map(|(rel, content)| {
            format::parse_task(&content)
                .0
                .filter(|t| t.goal.is_some())
                .map(|t| (rel, t))
        })
        .collect();
    for (rel, _) in &goals {
        let created = sched
            .execute(
                "INSERT OR IGNORE INTO goal_days (template, day, count, status) \
                 VALUES (?1, ?2, 0, 'open')",
                rusqlite::params![rel, today],
            )
            .unwrap_or(0);
        report.materialized += created;
    }
    // Past open days: evaluate under/over the target, fire actions once.
    let past_rows: Vec<(String, String, i64)> = sched
        .prepare("SELECT template, day, count FROM goal_days WHERE status = 'open' AND day < ?1")
        .and_then(|mut stmt| {
            let rows = stmt.query_map(rusqlite::params![today], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })?;
            Ok(rows.filter_map(Result::ok).collect::<Vec<_>>())
        })
        .unwrap_or_default();
    for (template_rel, day, count) in past_rows {
        let Some((_, task)) = goals.iter().find(|(rel, _)| *rel == template_rel) else {
            // Template deleted or no longer a goal — close the day
            // without consequences.
            let _ = sched.execute(
                "UPDATE goal_days SET status = 'success' WHERE template = ?1 AND day = ?2",
                rusqlite::params![template_rel, day],
            );
            continue;
        };
        let Some(goal) = &task.goal else { continue };
        let target = goal.target() as i64;
        let success = match goal.gtype {
            format::GoalType::Max => count <= target,
            format::GoalType::Min => count >= target,
        };
        if goal_day_resolve(&sched, &econ, app, agent_dir, &template_rel, &day, task, success, &mut report) {
            report.goal_days_evaluated += 1;
        }
    }

    // ── Task instances: escalate timeouts, fail past deadlines ──────────
    let task_lines = reconcile_tasks(&sched, &econ, app, agent_dir, now, &mut report);
    report.lines.extend(task_lines);

    report.lines.truncate(50);
    report
}

/// Fires of `expr` in [from, to] (UTC, inclusive-exclusive).
fn cron_fires_between(
    expr: &str,
    from: chrono::DateTime<chrono::Utc>,
    to: chrono::DateTime<chrono::Utc>,
) -> Result<Vec<chrono::DateTime<chrono::Utc>>, String> {
    use std::str::FromStr;
    let normalized = crate::validators::normalize_cron(expr);
    let schedule = cron::Schedule::from_str(&normalized).map_err(|e| e.to_string())?;
    Ok(schedule.after(&from).take_while(|t| *t <= to).collect())
}

/// Lapse any pending/in_progress occurrence of `rel` whose window ended,
/// firing failure actions (unless an exemption covers routines).
fn resolve_lapsed_routine(
    sched: &Connection,
    econ: &Connection,
    app: Option<&tauri::AppHandle>,
    agent_dir: &Path,
    rel: &str,
    content: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> (usize, usize, Vec<String>) {
    let rows: Vec<(String, String)> = match sched.prepare(
        "SELECT id, window_end FROM occurrences \
         WHERE container = ?1 AND status IN ('pending', 'in_progress') AND window_end < ?2",
    ) {
        Ok(mut stmt) => stmt
            .query_map(rusqlite::params![rel, ts(now)], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .map(|rows| rows.filter_map(Result::ok).collect())
            .unwrap_or_default(),
        Err(_) => Vec::new(),
    };
    let (routine, _) = format::parse_routine(content);
    let exempt = economy::exemption_active(econ, "routines").unwrap_or(false);

    let mut lapsed = 0;
    let mut fired = 0;
    let mut lines = Vec::new();
    // A distinct status for exempted misses lets the run-context streak
    // walk skip them without breaking the streak (exemptions protect
    // streaks — FORMAT.md §6).
    let lapse_status = if exempt { "lapsed-exempt" } else { "lapsed" };
    for (id, _window_end) in rows {
        // Mark first — structural idempotency before any side effects.
        let marked = sched
            .execute(
                "UPDATE occurrences SET status = ?2, resolved = ?3 WHERE id = ?1 \
                 AND status IN ('pending', 'in_progress')",
                rusqlite::params![id, lapse_status, ts(now)],
            )
            .unwrap_or(0);
        if marked == 0 {
            continue;
        }
        lapsed += 1;
        if exempt {
            lines.push(format!("{id}: lapsed (exempt — no failure fired)"));
            log_activity(agent_dir, "routine", "missed", &id);
            continue;
        }
        if let Some(routine) = &routine {
            fired += routine.failure.len();
            lines.extend(execute_actions(
                econ,
                sched,
                app,
                agent_dir,
                &routine.failure,
                &format!("{id}:failure"),
            ));
        }
        log_activity(agent_dir, "routine", "missed", &id);
        notify(
            app,
            "Routine lapsed",
            &routine
                .as_ref()
                .map(|r| r.title.clone())
                .unwrap_or_else(|| rel.to_string()),
        );
    }
    (lapsed, fired, lines)
}

/// Resolve a goal day: set status, fire success (always) or failure
/// (unless an active exemption covers `tasks` — the day then resolves
/// `exempt`, which the streak walks treat as neutral, like
/// `lapsed-exempt` for routines). The status is decided BEFORE the
/// guarded mark, so a re-reconcile can never re-decide an already-set
/// day. Returns true when the day transitioned.
fn goal_day_resolve(
    sched: &Connection,
    econ: &Connection,
    app: Option<&tauri::AppHandle>,
    agent_dir: &Path,
    template_rel: &str,
    day: &str,
    task: &format::TaskTemplate,
    success: bool,
    report: &mut ReconcileReport,
) -> bool {
    let exempt = !success && economy::exemption_active(econ, "tasks").unwrap_or(false);
    let new_status = if success {
        "success"
    } else if exempt {
        "exempt"
    } else {
        "failed"
    };
    let marked = sched
        .execute(
            "UPDATE goal_days SET status = ?3 WHERE template = ?1 AND day = ?2 AND status = 'open'",
            rusqlite::params![template_rel, day, new_status],
        )
        .unwrap_or(0);
    if marked == 0 {
        return false;
    }
    let source = format!(
        "goal:{template_rel}:{day}:{}",
        if success { "success" } else { "failure" }
    );
    if success {
        report.actions_fired += task.success.len();
        report
            .lines
            .extend(execute_actions(econ, sched, app, agent_dir, &task.success, &source));
    } else if exempt {
        report
            .lines
            .push(format!("{template_rel} {day}: failed (exempt — no failure fired)"));
    } else {
        report.actions_fired += task.failure.len();
        report
            .lines
            .extend(execute_actions(econ, sched, app, agent_dir, &task.failure, &source));
        log_activity(agent_dir, "goal", "broke", template_rel);
        notify(app, "Goal failed", &task.title);
    }
    true
}

/// Add `amount` (in the goal's unit) to the template's goal-day for `day`
/// and evaluate the immediate consequences: a `max` goal breached
/// (count over the target at log time) fails the day at once; a `min`
/// goal reached fires success the moment the target is met. Shared by
/// the log surface (`goal_log_inner`) and session completion
/// (`finish_run_inner`) — both do-surfaces just mark progress; the
/// accounting lives here. Returns the human-readable log lines.
fn apply_goal_progress(
    sched: &Connection,
    econ: &Connection,
    app: Option<&tauri::AppHandle>,
    agent_dir: &Path,
    template_rel: &str,
    task: &format::TaskTemplate,
    goal: &format::Goal,
    amount: i64,
    day: String,
) -> Result<Vec<String>, String> {
    sched
        .execute(
            "INSERT OR IGNORE INTO goal_days (template, day, count, status) VALUES (?1, ?2, 0, 'open')",
            rusqlite::params![template_rel, day],
        )
        .map_err(|e| e.to_string())?;
    sched
        .execute(
            "UPDATE goal_days SET count = count + ?3 WHERE template = ?1 AND day = ?2",
            rusqlite::params![template_rel, day, amount],
        )
        .map_err(|e| e.to_string())?;
    let (count, status): (i64, String) = sched
        .query_row(
            "SELECT count, status FROM goal_days WHERE template = ?1 AND day = ?2",
            rusqlite::params![template_rel, day],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .map_err(|e| e.to_string())?;

    // Time logs carry their magnitude so the activity log shows what the
    // minutes went to; count logs keep the bare template path.
    if goal.is_time() {
        log_activity(agent_dir, "goal", "log", &format!("{template_rel} +{amount}m"));
    } else {
        log_activity(agent_dir, "goal", "log", template_rel);
    }

    let mut lines = Vec::new();
    let mut report = ReconcileReport::default();
    let target = goal.target() as i64;
    if status == "open" {
        match goal.gtype {
            // Any progress beyond the target fails immediately.
            format::GoalType::Max if count > target => {
                if goal_day_resolve(sched, econ, app, agent_dir, template_rel, &day, task, false, &mut report) {
                    lines.push(format!("limit exceeded ({count}/{target}) — failure fired"));
                }
            }
            // Success the moment the target is reached.
            format::GoalType::Min if count >= target => {
                if goal_day_resolve(sched, econ, app, agent_dir, template_rel, &day, task, true, &mut report) {
                    lines.push("goal reached — success fired".to_string());
                }
            }
            _ => {}
        }
    }
    lines.extend(report.lines);
    Ok(lines)
}

/// Escalate elapsed timeouts and fail instances past their deadline.
fn reconcile_tasks(
    sched: &Connection,
    econ: &Connection,
    app: Option<&tauri::AppHandle>,
    agent_dir: &Path,
    now: chrono::DateTime<chrono::Utc>,
    report: &mut ReconcileReport,
) -> Vec<String> {
    let mut lines = Vec::new();
    let rows: Vec<(String, String, String, Option<String>, Option<String>, String, String)> = {
        let Ok(mut stmt) = sched.prepare(
            "SELECT iid, title, assigned, deadline, max_timeout, timeouts_json, fired_timeouts \
             FROM task_instances WHERE status IN ('assigned', 'in_progress')",
        ) else {
            return lines;
        };
        stmt.query_map([], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
            ))
        })
        .map(|rows| rows.filter_map(Result::ok).collect())
        .unwrap_or_default()
    };

    for (iid, title, assigned_s, deadline_s, max_timeout_s, timeouts_json, fired) in rows {
        let assigned = parse_ts(&assigned_s);
        let hard_deadline = [deadline_s.as_deref(), max_timeout_s.as_deref()]
            .iter()
            .filter_map(|s| *s)
            .min()
            .map(parse_ts);
        let lapsed = hard_deadline.map(|d| now > d).unwrap_or(false);

        // On a hard lapse, mark failed first — then the elapsed timeout
        // levels still fire (FORMAT.md §4.3: "the largest `after` whose
        // time has passed fires"), followed by the failure actions.
        if lapsed {
            let marked = sched
                .execute(
                    "UPDATE task_instances SET status = 'failed' WHERE iid = ?1 \
                     AND status IN ('assigned', 'in_progress')",
                    rusqlite::params![iid],
                )
                .unwrap_or(0);
            if marked > 0 {
                report.tasks_failed += 1;
            }
        }

        // Timeout escalation — each `after` level fires exactly once.
        if let Ok(rules) = serde_json::from_str::<Vec<format::TimeoutRule>>(&timeouts_json) {
            let fired_set: Vec<String> = fired
                .split(',')
                .filter(|s| !s.is_empty())
                .map(String::from)
                .collect();
            for rule in rules {
                let key = rule.after_secs.to_string();
                if fired_set.contains(&key) {
                    continue;
                }
                if now >= assigned + chrono::Duration::seconds(rule.after_secs as i64) {
                    sched
                        .execute(
                            "UPDATE task_instances SET fired_timeouts = \
                             CASE WHEN fired_timeouts = '' THEN ?2 \
                                  ELSE fired_timeouts || ',' || ?2 END WHERE iid = ?1",
                            rusqlite::params![iid, key],
                        )
                        .ok();
                    if economy::exemption_active(econ, "tasks").unwrap_or(false) {
                        lines.push(format!("{iid}: timeout {key}s (exempt — suppressed)"));
                        continue;
                    }
                    report.actions_fired += rule.actions.len();
                    lines.extend(execute_actions(
                        econ,
                        sched,
                        app,
                        agent_dir,
                        &rule.actions,
                        &format!("{iid}:t{key}"),
                    ));
                }
            }
        }

        if lapsed {
            if economy::exemption_active(econ, "tasks").unwrap_or(false) {
                lines.push(format!("{iid}: failed (exempt — no failure fired)"));
            } else if let Some(failure) = load_task_failure(sched, agent_dir, &iid) {
                report.actions_fired += failure.len();
                lines.extend(execute_actions(
                    econ,
                    sched,
                    app,
                    agent_dir,
                    &failure,
                    &format!("{iid}:failure"),
                ));
            }
            notify(app, "Task failed", &title);
        }
    }
    lines
}

/// Load a task template's failure actions (for lapse handling).
fn load_task_failure(sched: &Connection, agent_dir: &Path, iid: &str) -> Option<Vec<Action>> {
    let template: String = sched
        .query_row("SELECT template FROM task_instances WHERE iid = ?1", [iid], |r| {
            r.get(0)
        })
        .ok()?;
    let (_, full) = resolve_template(agent_dir, &template).ok()?;
    let content = std::fs::read_to_string(full).ok()?;
    format::parse_task(&content).0.map(|t| t.failure)
}

// ============================================================================
// Run lifecycle commands
// ============================================================================

// ============================================================================
// Run context (run-time variables)
// ============================================================================

/// Engine-provided run-context variables, handed to the JS runtime as the
/// `vars` object when a routine/task script starts (and read by TTS
/// `<if cond>` in standalone playback). `target` names the container the
/// context is for — `("routine", rel_path)` or `("task", template_name)` —
/// adding its history stats (`streak`, `done`, …). `None` yields
/// environment-only variables (standalone audio playback outside any run).
pub fn build_run_context(
    sched: &Connection,
    econ: &Connection,
    agent_dir: &Path,
    state_dir: &Path,
    target: Option<(&str, &str)>,
) -> serde_json::Map<String, serde_json::Value> {
    use chrono::{Datelike, Timelike};

    let mut vars = serde_json::Map::new();
    let local = crate::debug_time::now().with_timezone(&chrono::Local);
    const DAYS: [&str; 7] = [
        "sunday",
        "monday",
        "tuesday",
        "wednesday",
        "thursday",
        "friday",
        "saturday",
    ];
    let dow = local.weekday().num_days_from_sunday() as usize;
    vars.insert("weekday".into(), serde_json::json!(DAYS[dow]));
    vars.insert("is_weekend".into(), serde_json::json!(dow == 0 || dow == 6));
    vars.insert("hour".into(), serde_json::json!(local.hour() as i64));
    vars.insert("date".into(), serde_json::json!(local.day() as i64));
    vars.insert("month".into(), serde_json::json!(local.month() as i64));
    vars.insert(
        "points".into(),
        serde_json::json!(economy::balance(econ).unwrap_or(0)),
    );
    vars.insert(
        "locked".into(),
        serde_json::json!(
            crate::chastity::ChastityState::load(&state_dir.join("chastity.json")).locked
        ),
    );

    match target {
        Some(("task", template)) => collect_task_stats(sched, agent_dir, template, &mut vars),
        Some(("routine", rel)) | Some((_, rel)) => {
            collect_routine_stats(sched, rel, &local, &mut vars)
        }
        None => {}
    }
    vars
}

/// History stats for a routine, derived from the occurrence ledger.
fn collect_routine_stats(
    sched: &Connection,
    rel: &str,
    local: &chrono::DateTime<chrono::Local>,
    vars: &mut serde_json::Map<String, serde_json::Value>,
) {
    let scalar = |sql: &str| -> i64 {
        sched
            .query_row(sql, [rel], |r| r.get::<_, i64>(0))
            .unwrap_or(0)
    };
    let done = scalar(
        "SELECT COUNT(*) FROM occurrences WHERE container = ?1 AND status = 'completed'",
    );
    let fails = scalar("SELECT COUNT(*) FROM occurrences WHERE container = ?1 AND status IN ('failed', 'lapsed')");
    vars.insert("done".into(), serde_json::json!(done));
    vars.insert("fails".into(), serde_json::json!(fails));

    // Newest-first statuses; exempted misses (`lapsed-exempt`) are
    // streak-neutral. `streak` = leading completed run; `best_streak` =
    // longest completed run anywhere in history.
    let statuses: Vec<String> = {
        let mut stmt = match sched.prepare(
            "SELECT status FROM occurrences \
             WHERE container = ?1 AND status IN ('completed', 'failed', 'lapsed', 'lapsed-exempt') \
             ORDER BY COALESCE(resolved, started, created) DESC",
        ) {
            Ok(s) => s,
            Err(_) => return,
        };
        let collected: Vec<String> = match stmt.query_map([rel], |r| r.get::<_, String>(0)) {
            Ok(rows) => rows.filter_map(Result::ok).collect(),
            Err(_) => return,
        };
        collected
    };
    let mut streak: i64 = 0;
    for status in &statuses {
        match status.as_str() {
            "completed" => streak += 1,
            "lapsed-exempt" => {}
            _ => break,
        }
    }
    let mut best: i64 = 0;
    let mut run: i64 = 0;
    for status in statuses.iter().rev() {
        match status.as_str() {
            "completed" => {
                run += 1;
                best = best.max(run);
            }
            "lapsed-exempt" => {}
            _ => run = 0,
        }
    }
    vars.insert("streak".into(), serde_json::json!(streak));
    vars.insert("best_streak".into(), serde_json::json!(best));

    if done > 0 {
        let last: Option<String> = sched
            .query_row(
                "SELECT COALESCE(resolved, started, created) FROM occurrences \
                 WHERE container = ?1 AND status = 'completed' \
                 ORDER BY COALESCE(resolved, started, created) DESC LIMIT 1",
                [rel],
                |r| r.get(0),
            )
            .ok();
        if let Some(last) = last.and_then(|s| economy::parse_ts(&s)) {
            let days =
                (local.date_naive() - last.with_timezone(&chrono::Local).date_naive()).num_days();
            vars.insert("days_since_last".into(), serde_json::json!(days));
        }
    }
}

/// History stats for task instances of one template. For goal templates
/// the meaningful history is the goal-day ledger, not the (sparser)
/// session instances — when `goal_days` rows exist for the resolved
/// template path, `streak`/`best_streak` switch to goal-day semantics
/// (`success` counts, `exempt` is streak-neutral) and `today_count`
/// rides along. A goal row exists from the first reconcile onward, so
/// presence marks the template as a goal.
fn collect_task_stats(
    sched: &Connection,
    agent_dir: &Path,
    template: &str,
    vars: &mut serde_json::Map<String, serde_json::Value>,
) {
    let statuses: Vec<String> = {
        let mut stmt = match sched.prepare(
            "SELECT status FROM task_instances \
             WHERE template = ?1 AND status IN ('completed', 'failed') ORDER BY assigned DESC",
        ) {
            Ok(s) => s,
            Err(_) => return,
        };
        let collected: Vec<String> = match stmt.query_map([template], |r| r.get::<_, String>(0)) {
            Ok(rows) => rows.filter_map(Result::ok).collect(),
            Err(_) => return,
        };
        collected
    };
    let done = statuses.iter().filter(|s| s.as_str() == "completed").count() as i64;
    let fails = statuses.iter().filter(|s| s.as_str() == "failed").count() as i64;
    let mut streak: i64 = 0;
    for status in &statuses {
        match status.as_str() {
            "completed" => streak += 1,
            _ => break,
        }
    }
    let mut best: i64 = 0;
    let mut run: i64 = 0;
    for status in statuses.iter().rev() {
        if status == "completed" {
            run += 1;
            best = best.max(run);
        } else {
            run = 0;
        }
    }
    vars.insert("done".into(), serde_json::json!(done));
    vars.insert("fails".into(), serde_json::json!(fails));
    vars.insert("streak".into(), serde_json::json!(streak));
    vars.insert("best_streak".into(), serde_json::json!(best));

    // Goal-day stats, when this is a goal template with recorded days.
    let goal_rel = resolve_template(agent_dir, template)
        .map(|(rel, _)| rel)
        .unwrap_or_else(|_| format::template_to_path(template));
    let goal_statuses: Vec<String> = {
        let Ok(mut stmt) = sched.prepare(
            "SELECT status FROM goal_days \
             WHERE template = ?1 AND status IN ('success', 'failed', 'exempt') ORDER BY day DESC",
        ) else {
            return;
        };
        let collected = match stmt.query_map([&goal_rel], |r| r.get::<_, String>(0)) {
            Ok(rows) => rows.filter_map(Result::ok).collect(),
            Err(_) => return,
        };
        collected
    };
    if goal_statuses.is_empty() {
        return;
    }
    let mut streak: i64 = 0;
    for status in &goal_statuses {
        match status.as_str() {
            "success" => streak += 1,
            "exempt" => {}
            _ => break,
        }
    }
    let mut best: i64 = 0;
    let mut run: i64 = 0;
    for status in goal_statuses.iter().rev() {
        match status.as_str() {
            "success" => {
                run += 1;
                best = best.max(run);
            }
            "exempt" => {}
            _ => run = 0,
        }
    }
    vars.insert("streak".into(), serde_json::json!(streak));
    vars.insert("best_streak".into(), serde_json::json!(best));
    if let Ok((today_count, _)) = sched.query_row(
        "SELECT count, status FROM goal_days WHERE template = ?1 AND day = ?2",
        rusqlite::params![goal_rel, local_day(utc_now())],
        |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)),
    ) {
        vars.insert("today_count".into(), serde_json::json!(today_count));
    }
}

#[derive(Serialize)]
pub struct RunStart {
    pub run_id: String,
    pub title: String,
    pub kind: String, // "routine" | "task"
    pub routine: Option<format::Routine>,
    pub task: Option<format::TaskTemplate>,
    /// The raw JS body (everything after the `---*/` line, verbatim) — the
    /// frontend feeds it to the sandboxed script runtime.
    pub body: String,
    /// Engine-computed run-context variables handed to the JS runtime as
    /// its `vars` object (weekday, hour, points, streak, done, …).
    pub vars: serde_json::Map<String, serde_json::Value>,
    /// 1-based file line of the body's first line (runtime error-line
    /// remap — see `format::js_body_first_line`).
    pub body_first_line: usize,
}

/// The slim `v2_start_run` result: the body/vars no longer cross to the
/// webview (the run starts Rust-side); the session view attaches via
/// events.
#[derive(Serialize, Debug)]
pub struct RunStartView {
    pub run_id: String,
    pub title: String,
    pub kind: String,
}

pub(crate) fn parse_errors(diags: &[format::Diag]) -> Option<String> {
    let errors: Vec<&str> = diags
        .iter()
        .filter(|d| d.severity == format::Severity::Error)
        .map(|d| d.message.as_str())
        .collect();
    if errors.is_empty() {
        None
    } else {
        Some(errors.join("; "))
    }
}

#[tauri::command]
pub async fn v2_start_run(
    kind: String,
    ref_id: String,
    occurrence: Option<String>,
    app: tauri::AppHandle,
    state: State<'_, AppState>,
) -> Result<RunStartView, String> {
    let agent_dir = state.agent_dir.clone();
    let state_dir = state.state_dir.clone();
    let entry_path = format!("/{}", ref_id.replace('\\', "/").trim_start_matches('/'));
    let run = tauri::async_runtime::spawn_blocking(move || {
        start_run_inner(&agent_dir, &state_dir, &kind, &ref_id, occurrence.as_deref())
    })
    .await
    .map_err(|e| e.to_string())??;

    // The body/vars never cross to the webview: the run context starts
    // Rust-side (one worker thread; a still-live run_id reattaches).
    state.js.start(crate::js::StartSpec {
        kind: if run.kind == "task" {
            crate::js::ops::RunKind::Task
        } else {
            crate::js::ops::RunKind::Routine
        },
        run_id: run.run_id.clone(),
        title: run.title.clone(),
        body: run.body,
        entry_path,
        vars: run.vars,
        mode: crate::js::ops::RunMode::Attached(app),
        body_first_line: run.body_first_line,
        setup: None,
    })?;

    Ok(RunStartView {
        run_id: run.run_id,
        title: run.title,
        kind: run.kind,
    })
}

/// Core of `v2_start_run`, split out so tests can drive it without a
/// Tauri runtime. Claims/creates the occurrence, parses the container's
/// front matter, and returns the raw JS body plus the run-context vars
/// alongside the occurrence info.
fn start_run_inner(
    agent_dir: &Path,
    state_dir: &Path,
    kind: &str,
    ref_id: &str,
    occurrence: Option<&str>,
) -> Result<RunStart, String> {
    let sched = open(&state_dir.join("schedule.db"))?;
    let econ = open(&state_dir.join("economy.db"))?;
    let now = utc_now();

    if kind == "task" {
        let (title, template): (String, String) = sched.query_row(
            "SELECT title, template FROM task_instances WHERE iid = ?1",
            [ref_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        ).map_err(|_| format!("unknown task instance `{ref_id}`"))?;
        if !sched.execute(
            "UPDATE task_instances SET status = 'in_progress', started = COALESCE(started, ?2) \
             WHERE iid = ?1 AND status IN ('assigned', 'in_progress')",
            [ref_id, &ts(now)],
        ).map(|n| n > 0).unwrap_or(false) {
            return Err("task instance is no longer open".into());
        }
        let (_, full) = resolve_template(agent_dir, &template)?;
        let content = std::fs::read_to_string(full).map_err(|e| e.to_string())?;
        let (task, diags) = format::parse_task(&content);
        if let Some(e) = parse_errors(&diags) {
            return Err(format!("task template invalid: {e}"));
        }
        let task = task.ok_or("task parse failed")?;
        let vars = build_run_context(&sched, &econ, agent_dir, state_dir, Some(("task", template.as_str())));
        let body_first_line = body_first_line_of(&content);
        return Ok(RunStart {
            run_id: ref_id.to_string(),
            title,
            kind: "task".into(),
            routine: None,
            body: task.body.clone(),
            task: Some(task),
            vars,
            body_first_line,
        });
    }

    // Routine.
    let full = crate::bash::resolve_under(agent_dir, ref_id)?;
    let content = std::fs::read_to_string(&full).map_err(|e| e.to_string())?;
    let (routine, diags) = format::parse_routine(&content);
    if let Some(e) = parse_errors(&diags) {
        return Err(format!("routine invalid: {e}"));
    }
    let routine = routine.ok_or("routine parse failed")?;

    // Resume an in-progress occurrence if one exists.
    if let Ok((id,)) = sched.query_row(
        "SELECT id FROM occurrences WHERE container = ?1 AND status = 'in_progress' \
         ORDER BY started DESC LIMIT 1",
        [ref_id],
        |r| Ok((r.get(0)?,)),
    ) {
        let vars = build_run_context(&sched, &econ, agent_dir, state_dir, Some(("routine", ref_id)));
        return Ok(RunStart {
            run_id: id,
            title: routine.title.clone(),
            kind: "routine".into(),
            body: routine.body.clone(),
            routine: Some(routine),
            task: None,
            vars,
            body_first_line: body_first_line_of(&content),
        });
    }

    let run_id = if routine.schedule.is_none() {
        // On-demand: enforce cooldown (starts) and limit (completions).
        if let Some(cooldown) = routine.cooldown_secs {
            let last: Option<String> = sched
                .query_row(
                    "SELECT started FROM occurrences \
                     WHERE container = ?1 AND started IS NOT NULL \
                     ORDER BY started DESC LIMIT 1",
                    [ref_id],
                    |r| r.get(0),
                )
                .ok();
            if let Some(last) = last {
                let until = parse_ts(&last) + chrono::Duration::seconds(cooldown as i64);
                if now < until {
                    return Err(format!(
                        "cooldown active — try again in {}",
                        humanize((until - now).num_seconds())
                    ));
                }
            }
        }
        if let Some(limit) = &routine.limit {
            let completions: Vec<String> = {
                let mut stmt = sched.prepare(
                    "SELECT resolved FROM occurrences WHERE container = ?1 \
                     AND status = 'completed' AND resolved IS NOT NULL",
                ).map_err(|e| e.to_string())?;
                let rows = stmt.query_map([ref_id], |r| r.get(0)).map_err(|e| e.to_string())?;
                rows.filter_map(Result::ok).collect()
            };
            let today_s = local_day(now);
            let daily: usize = completions
                .iter()
                .filter(|c| local_day(parse_ts(c)) == today_s)
                .count();
            let total = completions.len();
            if let Some(d) = limit.daily {
                if daily >= d as usize {
                    return Err(format!(
                        "daily limit reached ({daily}/{} rewarded completions today)",
                        d
                    ));
                }
            }
            if let Some(t) = limit.total {
                if total >= t as usize {
                    return Err(format!("total limit reached ({total}/{t} completions)"));
                }
            }
        }
        format!(
            "routine:{ref_id}:adhoc:{}{}",
            now.timestamp_micros(),
            rand::random::<u32>()
        )
    } else if let Some(occ) = occurrence {
        occ.to_string()
    } else {
        // Scheduled start from the library: claim the occurrence whose
        // window is open, else the next pending one, else ad-hoc now.
        let now_s = ts(now);
        if let Ok((id,)) = sched.query_row(
            "SELECT id FROM occurrences WHERE container = ?1 AND status = 'pending' \
             AND due <= ?2 AND window_end > ?2 ORDER BY due DESC LIMIT 1",
            rusqlite::params![ref_id, now_s],
            |r| Ok((r.get(0)?,)),
        ) {
            id
        } else if let Ok((id,)) = sched.query_row(
            "SELECT id FROM occurrences WHERE container = ?1 AND status = 'pending' \
             ORDER BY due ASC LIMIT 1",
            [ref_id],
            |r| Ok((r.get(0)?,)),
        ) {
            id
        } else {
            format!(
                "routine:{ref_id}:adhoc:{}{}",
                now.timestamp_micros(),
                rand::random::<u32>()
            )
        }
    };

    let window_end = ts(
        now + chrono::Duration::seconds(
            routine.timeframe_secs.map(|s| s as i64).unwrap_or(DEFAULT_WINDOW_SECS),
        ),
    );
    sched.execute(
        "INSERT INTO occurrences (id, kind, container, due, window_end, status, created, started) \
         VALUES (?1, 'routine', ?2, ?3, ?4, 'in_progress', ?3, ?3) \
         ON CONFLICT(id) DO UPDATE SET status = 'in_progress', started = ?3",
        rusqlite::params![run_id, ref_id, ts(now), window_end],
    ).map_err(|e| e.to_string())?;
    log_activity(agent_dir, "routine", "start", &run_id);
    let vars = build_run_context(&sched, &econ, agent_dir, state_dir, Some(("routine", ref_id)));
    Ok(RunStart {
        run_id,
        title: routine.title.clone(),
        kind: "routine".into(),
        body: routine.body.clone(),
        routine: Some(routine),
        task: None,
        vars,
        body_first_line: body_first_line_of(&content),
    })
}

/// 1-based file line of the body's first line, recomputed from the
/// container's front matter (the runtime remaps boa's module-relative
/// error lines with it).
pub(crate) fn body_first_line_of(content: &str) -> usize {
    match format::split_js_frontmatter(content) {
        format::JsFrontmatter::Block { fm, .. } => format::js_body_first_line(&fm),
        _ => 3,
    }
}

// ============================================================================
// Programs (js/*.js) — on-demand JS runs, no scheduling of their own
// ============================================================================

/// Parse `js/<name>.js` and start it as a `RunKind::Program` run context.
/// Shared by the `js {src}` action (fire-and-forget, attached) and the
/// `js` bash builtin (agent-started, headless, waits for settle).
/// Programs have no occurrence and no success/failure actions — settle is
/// log-only (`engine_settle`'s Program arm).
pub fn start_program(
    agent_dir: &Path,
    state_dir: &Path,
    sched: &Connection,
    econ: &Connection,
    js: &crate::js::Runtime,
    mode: crate::js::ops::RunMode,
    src: &str,
) -> Result<RunStartView, String> {
    if src.contains("..")
        || !src.starts_with("js/")
        || !(src.to_ascii_lowercase().ends_with(".js") || src.to_ascii_lowercase().ends_with(".ts"))
    {
        return Err(format!("`{src}`: programs live at `js/<name>.js` or `js/<name>.ts`"));
    }
    let full = crate::bash::resolve_under(agent_dir, src)?;
    let content = std::fs::read_to_string(&full).map_err(|e| format!("`{src}`: {e}"))?;
    let (program, diags) = format::parse_program(&content);
    if let Some(e) = parse_errors(&diags) {
        return Err(format!("program invalid: {e}"));
    }
    let program = program.ok_or("program parse failed")?;
    let now = utc_now();
    let run_id = format!(
        "program:{src}:{}{}",
        now.timestamp_micros(),
        rand::random::<u32>()
    );
    let vars = build_run_context(sched, econ, agent_dir, state_dir, None);
    let view = RunStartView {
        run_id: run_id.clone(),
        title: program.title.clone(),
        kind: "program".into(),
    };
    js.start(crate::js::StartSpec {
        kind: crate::js::ops::RunKind::Program,
        run_id,
        title: program.title,
        body: program.body,
        entry_path: format!("/{src}"),
        vars,
        mode,
        body_first_line: body_first_line_of(&content),
        setup: None,
    })?;
    log_activity(agent_dir, "program", "start", src);
    Ok(view)
}

// ============================================================================
// Screens (screens/*.js) — stay-mounted UI run contexts (§7)
// ============================================================================

/// One row of the Today Screens listing: the sandbox-relative path, the
/// front-matter title, and the parse error (when the file doesn't parse
/// — Today shows it and refuses to open).
#[derive(Serialize)]
pub struct ScreenCard {
    pub path: String,
    pub title: Option<String>,
    pub error: Option<String>,
}

/// Parse `screens/<name>.js` and start it as a `RunKind::Screen` run
/// context. Screens are stay-mounted UI surfaces (§7): fresh render on
/// open, never resolve, torn down on navigation, and the engine records
/// nothing about them (no occurrence, no activity line, no actions —
/// `engine_settle`'s Screen arm).
///
/// Headless degradation (the design's "always Attached — screens are a
/// UI concept", §7): there is no headless screen. A screen opened
/// without a webview is a NO-OP — refused with a clear error, nothing
/// starts, nothing records. The runtime core itself stays mode-agnostic
/// (tests drive `StartSpec` directly); this gate is the engine layer's
/// policy.
pub fn start_screen(
    agent_dir: &Path,
    state_dir: &Path,
    sched: &Connection,
    econ: &Connection,
    js: &crate::js::Runtime,
    mode: crate::js::ops::RunMode,
    src: &str,
) -> Result<RunStartView, String> {
    if src.contains("..")
        || !src.starts_with("screens/")
        || !(src.to_ascii_lowercase().ends_with(".js") || src.to_ascii_lowercase().ends_with(".ts"))
    {
        return Err(format!(
            "`{src}`: screens live at `screens/<name>.js` or `screens/<name>.ts`"
        ));
    }
    let full = crate::bash::resolve_under(agent_dir, src)?;
    let content = std::fs::read_to_string(&full).map_err(|e| format!("`{src}`: {e}"))?;
    let (screen, diags) = format::parse_screen(&content);
    if let Some(e) = parse_errors(&diags) {
        return Err(format!("screen invalid: {e}"));
    }
    let screen = screen.ok_or("screen parse failed")?;
    if matches!(mode, crate::js::ops::RunMode::Headless) {
        return Err(
            "screens are a UI concept (always attached) — there is no headless screen to open"
                .into(),
        );
    }
    let now = utc_now();
    let run_id = format!(
        "screen:{src}:{}{}",
        now.timestamp_micros(),
        rand::random::<u32>()
    );
    let vars = build_run_context(sched, econ, agent_dir, state_dir, None);
    let view = RunStartView {
        run_id: run_id.clone(),
        title: screen.title.clone(),
        kind: "screen".into(),
    };
    js.start(crate::js::StartSpec {
        kind: crate::js::ops::RunKind::Screen,
        run_id,
        title: screen.title,
        body: screen.body,
        entry_path: format!("/{src}"),
        vars,
        mode,
        body_first_line: body_first_line_of(&content),
        setup: None,
    })?;
    // No `log_activity` open line: screens record nothing (§7) — and a
    // surface that mounts on every navigation must not spam the log.
    Ok(view)
}

/// Open a screen (the ScreenView host). Always attached — the user just
/// navigated to it. The returned run id stays live until the view tears
/// it down (`tm_teardown_run` on unmount); nothing records engine-side.
#[tauri::command]
pub async fn open_screen(
    path: String,
    app: tauri::AppHandle,
    state: State<'_, AppState>,
) -> Result<RunStartView, String> {
    let agent_dir = state.agent_dir.clone();
    let state_dir = state.state_dir.clone();
    let js = state.js.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let sched = open(&state_dir.join("schedule.db"))?;
        let econ = open(&state_dir.join("economy.db"))?;
        start_screen(
            &agent_dir,
            &state_dir,
            &sched,
            &econ,
            &js,
            crate::js::ops::RunMode::Attached(app),
            &path,
        )
    })
    .await
    .map_err(|e| e.to_string())?
}

/// List `screens/*.js` for the Today Screens section: parse for
/// titles/diags (same spirit as the design's Programs listing). Missing
/// directory → empty list. Recursive and sorted by path.
#[tauri::command]
pub async fn list_screens(state: State<'_, AppState>) -> Result<Vec<ScreenCard>, String> {
    let agent_dir = state.agent_dir.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let root = agent_dir.join("screens");
        let mut cards = Vec::new();
        let mut stack = vec![root.clone()];
        while let Some(dir) = stack.pop() {
            let Ok(rd) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in rd.flatten() {
                let p = entry.path();
                if p.is_dir() {
                    stack.push(p);
                    continue;
                }
                let is_body = p
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(|e| e.eq_ignore_ascii_case("js") || e.eq_ignore_ascii_case("ts"))
                    .unwrap_or(false);
                if !is_body {
                    continue;
                }
                let rel = p
                    .strip_prefix(&agent_dir)
                    .map(|r| r.to_string_lossy().replace('\\', "/"))
                    .unwrap_or_else(|_| p.to_string_lossy().replace('\\', "/"));
                let content = std::fs::read_to_string(&p).unwrap_or_default();
                let (screen, diags) = format::parse_screen(&content);
                cards.push(ScreenCard {
                    title: screen.map(|s| s.title),
                    error: parse_errors(&diags),
                    path: rel,
                });
            }
        }
        cards.sort_by(|a, b| a.path.cmp(&b.path));
        cards
    })
    .await
    .map_err(|e| e.to_string())
}

/// Run-context variables for playback outside a session: `ref_id` absent
/// (or not a recognized container path) yields environment-only variables
/// (`weekday`, `points`, `locked`, …) — the standalone-player default.
#[tauri::command]
pub async fn v2_context(
    ref_id: Option<String>,
    state: State<'_, AppState>,
) -> Result<serde_json::Map<String, serde_json::Value>, String> {
    let agent_dir = state.agent_dir.clone();
    let state_dir = state.state_dir.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let sched = open(&state_dir.join("schedule.db"))?;
        let econ = open(&state_dir.join("economy.db"))?;
        let target = ref_id.as_deref().map(|r| {
            if let Some(stem) = r.strip_prefix("tasks/").or_else(|| r.strip_prefix("tasks\\")) {
                let stem = stem.strip_suffix(".js").unwrap_or(stem);
                ("task", stem.to_string())
            } else {
                ("routine", r.to_string())
            }
        });
        Ok(build_run_context(
            &sched,
            &econ,
            &agent_dir,
            &state_dir,
            target.as_ref().map(|(k, r)| (*k, r.as_str())),
        ))
    })
    .await
    .map_err(|e| e.to_string())?
}

fn humanize(secs: i64) -> String {
    if secs >= 3600 {
        format!("{}h {}m", secs / 3600, (secs % 3600) / 60)
    } else if secs >= 60 {
        format!("{}m", secs / 60)
    } else {
        format!("{secs}s")
    }
}

#[derive(Serialize)]
pub struct RunOutcome {
    pub lines: Vec<String>,
    pub balance: i64,
}

#[tauri::command]
pub async fn v2_finish_run(
    run_id: String,
    app: tauri::AppHandle,
    state: State<'_, AppState>,
) -> Result<RunOutcome, String> {
    let agent_dir = state.agent_dir.clone();
    let state_dir = state.state_dir.clone();
    tauri::async_runtime::spawn_blocking(move || {
        finish_run_inner(&agent_dir, &state_dir, Some(&app), &run_id)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Core of `v2_finish_run`, split out so tests can drive it without a
/// Tauri runtime. Completion is window-guarded (FORMAT.md §4.1/§4.2):
/// only a still-open run whose window has not ended may complete, so a
/// finish arriving after reconcile lapsed the run (or after the window
/// ended but before the next reconcile) can never fire the success
/// actions on top of the failure side.
pub fn finish_run_inner(
    agent_dir: &Path,
    state_dir: &Path,
    app: Option<&tauri::AppHandle>,
    run_id: &str,
) -> Result<RunOutcome, String> {
    let sched = open(&state_dir.join("schedule.db"))?;
    let econ = open(&state_dir.join("economy.db"))?;
    let now = utc_now();
    let now_s = ts(now);

    if let Some((_, template)) = as_task_instance(&sched, run_id) {
        let (_, full) = resolve_template(&agent_dir, &template)?;
        let content = std::fs::read_to_string(full).map_err(|e| e.to_string())?;
        let (task, _) = format::parse_task(&content);
        // Guard: reconcile fails an instance once `now` passes its hard
        // deadline (`deadline` / `max_timeout`, whichever is sooner), so a
        // completion past that point — or for an already-resolved
        // instance — must not flip it to completed. The failure side
        // fires (or already fired) from reconcile, exactly once. The
        // resolution timestamp rides the same guarded write, so goal
        // progress below (which it feeds) can never double-count.
        let marked = sched
            .execute(
                "UPDATE task_instances SET status = 'completed', resolved = ?2 WHERE iid = ?1 \
                 AND status IN ('assigned', 'in_progress') \
                 AND (deadline IS NULL OR deadline >= ?3) \
                 AND (max_timeout IS NULL OR max_timeout >= ?3)",
                rusqlite::params![run_id, now_s, now_s],
            )
            .map_err(|e| e.to_string())?;
        if marked == 0 {
            return Ok(RunOutcome {
                lines: vec![format!(
                    "{run_id}: completion ignored — instance already resolved or past its deadline \
                     (failure fires on reconcile)"
                )],
                balance: economy::balance(&econ)?,
            });
        }
        let mut lines = Vec::new();
        if let Some(task) = &task {
            // Goal templates: completing the session marks progress on
            // the goal day — count goals +1 per completed run, minutes
            // goals + the elapsed run minutes (resolved − started,
            // clamped 1..=1440). The do-surface is orthogonal to the
            // accounting; this is the session surface's marking step.
            if let Some(goal) = &task.goal {
                let (template_rel, _) = resolve_template(agent_dir, &template)?;
                let amount = if goal.is_time() {
                    let started: Option<String> = sched
                        .query_row(
                            "SELECT COALESCE(started, assigned) FROM task_instances WHERE iid = ?1",
                            [run_id],
                            |r| r.get(0),
                        )
                        .ok();
                    let started = started.as_deref().and_then(economy::parse_ts).unwrap_or(now);
                    (now - started).num_minutes().clamp(1, 24 * 60)
                } else {
                    1
                };
                match apply_goal_progress(
                    &sched,
                    &econ,
                    app,
                    agent_dir,
                    &template_rel,
                    task,
                    goal,
                    amount,
                    local_day(now),
                ) {
                    Ok(mut goal_lines) => lines.append(&mut goal_lines),
                    Err(e) => lines.push(format!("goal progress failed: {e}")),
                }
            }
            lines.extend(execute_actions(
                &econ,
                &sched,
                app,
                agent_dir,
                &task.success,
                &format!("{run_id}:success"),
            ));
        }
        log_activity(agent_dir, "task", "done", run_id);
        return Ok(RunOutcome {
            lines,
            balance: economy::balance(&econ)?,
        });
    }

    let container: String = sched
        .query_row("SELECT container FROM occurrences WHERE id = ?1", [run_id], |r| r.get(0))
        .map_err(|_| format!("unknown run `{run_id}`"))?;
    // Guard: reconcile lapses an occurrence once `now` passes `window_end`
    // (the routine's `timeframe`), mirroring this condition — whichever
    // side marks first wins, and the other is a no-op.
    let marked = sched
        .execute(
            "UPDATE occurrences SET status = 'completed', resolved = ?2 WHERE id = ?1 \
             AND status IN ('pending', 'in_progress') AND window_end >= ?3",
            rusqlite::params![run_id, now_s, now_s],
        )
        .map_err(|e| e.to_string())?;
    if marked == 0 {
        return Ok(RunOutcome {
            lines: vec![format!(
                "{run_id}: completion ignored — window lapsed or occurrence already resolved \
                 (failure fires on reconcile)"
            )],
            balance: economy::balance(&econ)?,
        });
    }
    let full = crate::bash::resolve_under(agent_dir, &container)?;
    let content = std::fs::read_to_string(full).map_err(|e| e.to_string())?;
    let (routine, _) = format::parse_routine(&content);
    let actions = routine.map(|r| r.success).unwrap_or_default();
    let lines = execute_actions(&econ, &sched, app, agent_dir, &actions, &format!("{run_id}:success"));
    log_activity(agent_dir, "routine", "done", &container);
    Ok(RunOutcome {
        lines,
        balance: economy::balance(&econ)?,
    })
}

#[tauri::command]
pub async fn v2_fail_run(
    run_id: String,
    app: tauri::AppHandle,
    state: State<'_, AppState>,
) -> Result<RunOutcome, String> {
    let agent_dir = state.agent_dir.clone();
    let state_dir = state.state_dir.clone();
    tauri::async_runtime::spawn_blocking(move || {
        fail_run_inner(&agent_dir, &state_dir, Some(&app), &run_id)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Core of `v2_fail_run`, split out so the js runtime's worker (and the
/// give-up command) can drive the failure path without a Tauri command.
pub fn fail_run_inner(
    agent_dir: &Path,
    state_dir: &Path,
    app: Option<&tauri::AppHandle>,
    run_id: &str,
) -> Result<RunOutcome, String> {
    let sched = open(&state_dir.join("schedule.db"))?;
    let econ = open(&state_dir.join("economy.db"))?;
    let now = utc_now();

    // Task instance give-up. Guard: only an unresolved instance may
    // fail — a give-up racing the body's natural completion must never
    // flip a completed instance or double-fire actions; whichever side
    // marks first wins, mirroring finish_run_inner.
    if let Some((_, template)) = as_task_instance(&sched, run_id) {
        let marked = sched.execute(
            "UPDATE task_instances SET status = 'failed', resolved = ?2 WHERE iid = ?1 \
             AND status IN ('assigned', 'in_progress')",
            rusqlite::params![run_id, ts(now)],
        ).map_err(|e| e.to_string())?;
        if marked == 0 {
            return Ok(RunOutcome {
                lines: vec![format!(
                    "{run_id}: failure ignored — instance already resolved"
                )],
                balance: economy::balance(&econ)?,
            });
        }
        let (_, full) = resolve_template(agent_dir, &template)?;
        let content = std::fs::read_to_string(full).map_err(|e| e.to_string())?;
        let (task, _) = format::parse_task(&content);
        let actions = task.map(|t| t.failure).unwrap_or_default();
        let lines = if economy::exemption_active(&econ, "tasks").unwrap_or(false) {
            vec!["give-up recorded (exempt — no failure fired)".into()]
        } else {
            execute_actions(&econ, &sched, app, agent_dir, &actions, &format!("{run_id}:failure"))
        };
        log_activity(agent_dir, "task", "quit", run_id);
        return Ok(RunOutcome {
            lines,
            balance: economy::balance(&econ)?,
        });
    }

    let container: String = sched
        .query_row("SELECT container FROM occurrences WHERE id = ?1", [run_id], |r| r.get(0))
        .map_err(|_| format!("unknown run `{run_id}`"))?;
    // Same guard on the occurrence arm: a give-up that loses the race to
    // the run's own completion is a no-op.
    let marked = sched.execute(
        "UPDATE occurrences SET status = 'failed', resolved = ?2 WHERE id = ?1 \
         AND status IN ('pending', 'in_progress')",
        rusqlite::params![run_id, ts(now)],
    ).map_err(|e| e.to_string())?;
    if marked == 0 {
        return Ok(RunOutcome {
            lines: vec![format!(
                "{run_id}: failure ignored — occurrence already resolved"
            )],
            balance: economy::balance(&econ)?,
        });
    }
    let full = crate::bash::resolve_under(agent_dir, &container)?;
    let content = std::fs::read_to_string(full).map_err(|e| e.to_string())?;
    let (routine, _) = format::parse_routine(&content);
    let actions = routine.map(|r| r.failure).unwrap_or_default();
    let lines = if economy::exemption_active(&econ, "routines").unwrap_or(false) {
        vec!["give-up recorded (exempt — no failure fired)".into()]
    } else {
        execute_actions(&econ, &sched, app, agent_dir, &actions, &format!("{run_id}:failure"))
    };
    log_activity(agent_dir, "routine", "quit", &container);
    Ok(RunOutcome {
        lines,
        balance: economy::balance(&econ)?,
    })
}

/// If `run_id` names a task instance, return `(iid, template)`.
fn as_task_instance(sched: &Connection, run_id: &str) -> Option<(String, String)> {
    sched
        .query_row(
            "SELECT iid, template FROM task_instances WHERE iid = ?1",
            [run_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .ok()
}

// ============================================================================
// Goal log command (the zero-friction do-surface)
// ============================================================================

#[derive(Serialize, Debug)]
pub struct GoalLogResult {
    /// The day's total, in the goal's unit.
    pub count: i64,
    pub target: i64,
    pub gtype: String,
    /// `count` goals tick one per log; `minutes` goals log an amount.
    pub unit: String,
    pub status: String,
    pub title: String,
    pub lines: Vec<String>,
    pub balance: i64,
}

#[tauri::command]
pub async fn v2_goal_log(
    template: String,
    minutes: Option<i64>,
    app: tauri::AppHandle,
    state: State<'_, AppState>,
) -> Result<GoalLogResult, String> {
    let agent_dir = state.agent_dir.clone();
    let state_dir = state.state_dir.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let sched = open(&state_dir.join("schedule.db"))?;
        let econ = open(&state_dir.join("economy.db"))?;
        goal_log_inner(&sched, &econ, Some(&app), &agent_dir, &template, minutes)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Core of `v2_goal_log`, split out so tests can drive it without a Tauri
/// runtime. Count goals tick one per call; time goals add `minutes`
/// (1–1440 per call) to the day's total. This is the zero-friction
/// do-surface for body-less goal templates — it creates no task instance
/// and starts no session; the accounting is engine-side.
fn goal_log_inner(
    sched: &Connection,
    econ: &Connection,
    app: Option<&tauri::AppHandle>,
    agent_dir: &Path,
    template: &str,
    minutes: Option<i64>,
) -> Result<GoalLogResult, String> {
    let (rel, full) = resolve_template(agent_dir, template)?;
    let content = std::fs::read_to_string(full).map_err(|e| e.to_string())?;
    let (task, diags) = format::parse_task(&content);
    if let Some(e) = parse_errors(&diags) {
        return Err(format!("task template invalid: {e}"));
    }
    let task = task.ok_or("task parse failed")?;
    let Some(goal) = task.goal.clone() else {
        return Err(format!("`{rel}` sets no `goal` — there is nothing to log"));
    };

    // Unit contract: a `minutes` goal takes an amount, a count goal
    // doesn't (one tap = one occurrence).
    let amount = match (goal.is_time(), minutes) {
        (true, Some(m)) if (1..=24 * 60).contains(&m) => m,
        (true, Some(m)) => {
            return Err(format!("minutes must be between 1 and 1440 per log (got {m})"))
        }
        (true, None) => {
            return Err("this goal logs minutes — pass an amount with each log".into())
        }
        (false, Some(_)) => {
            return Err("this goal logs counts, one per log — no amount expected".into())
        }
        (false, None) => 1,
    };

    let today = local_day(utc_now());
    let lines = apply_goal_progress(
        sched,
        econ,
        app,
        agent_dir,
        &rel,
        &task,
        &goal,
        amount,
        today.clone(),
    )?;

    let (count, status): (i64, String) = sched
        .query_row(
            "SELECT count, status FROM goal_days WHERE template = ?1 AND day = ?2",
            rusqlite::params![rel, today],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .map_err(|e| e.to_string())?;
    let unit = if goal.is_time() { "minutes" } else { "count" };
    Ok(GoalLogResult {
        count,
        target: goal.target() as i64,
        gtype: match goal.gtype {
            format::GoalType::Max => "max".into(),
            format::GoalType::Min => "min".into(),
        },
        unit: unit.into(),
        status,
        title: task.title,
        lines,
        balance: economy::balance(econ)?,
    })
}

#[derive(Serialize)]
pub struct PurchaseResult {
    pub lines: Vec<String>,
    pub balance: i64,
}

// ============================================================================
// Goal detail (drives the goal inspector in the Today view)
// ============================================================================

#[derive(Serialize)]
pub struct GoalDay {
    pub day: String,
    pub count: i64,
    pub status: String,
}

#[derive(Serialize)]
pub struct GoalDetail {
    pub title: String,
    /// The parsed `goal:` block (target/unit/type), for the inspector.
    pub goal: format::Goal,
    pub success: Vec<Action>,
    pub failure: Vec<Action>,
    /// Recorded days, newest first (capped at 60).
    pub history: Vec<GoalDay>,
}

#[tauri::command]
pub async fn v2_goal_history(
    template: String,
    state: State<'_, AppState>,
) -> Result<GoalDetail, String> {
    let agent_dir = state.agent_dir.clone();
    let state_dir = state.state_dir.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let sched = open(&state_dir.join("schedule.db"))?;
        let (rel, full) = resolve_template(&agent_dir, &template)?;
        let content = std::fs::read_to_string(full).map_err(|e| e.to_string())?;
        let (task, diags) = format::parse_task(&content);
        if let Some(e) = parse_errors(&diags) {
            return Err(format!("task template invalid: {e}"));
        }
        let task = task.ok_or("task parse failed")?;
        let goal = task.goal.ok_or_else(|| format!("`{rel}` sets no `goal`"))?;
        let history: Vec<GoalDay> = sched
            .prepare(
                "SELECT day, count, status FROM goal_days \
                 WHERE template = ?1 ORDER BY day DESC LIMIT 60",
            )
            .and_then(|mut stmt| {
                let rows = stmt.query_map([&rel], |r| {
                    Ok(GoalDay {
                        day: r.get(0)?,
                        count: r.get(1)?,
                        status: r.get(2)?,
                    })
                })?;
                Ok(rows.filter_map(Result::ok).collect())
            })
            .map_err(|e| e.to_string())?;
        Ok(GoalDetail {
            title: task.title,
            goal,
            success: task.success,
            failure: task.failure,
            history,
        })
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn v2_purchase(
    entry: String,
    app: tauri::AppHandle,
    state: State<'_, AppState>,
) -> Result<PurchaseResult, String> {
    let agent_dir = state.agent_dir.clone();
    let state_dir = state.state_dir.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let sched = open(&state_dir.join("schedule.db"))?;
        let econ = open(&state_dir.join("economy.db"))?;
        let full = crate::bash::resolve_under(&agent_dir, &entry)?;
        let content = std::fs::read_to_string(&full).map_err(|e| e.to_string())?;
        let (store, diags) = format::parse_store_entry(&content);
        if let Some(e) = parse_errors(&diags) {
            return Err(format!("store entry invalid: {e}"));
        }
        let store = store.ok_or("store entry parse failed")?;

        if let Some(initial) = store.stock {
            let stock = economy::stock_for(&econ, &entry, initial, store.restock.as_deref())?;
            if stock.is_some_and(|s| s <= 0) {
                return Err("out of stock".into());
            }
        }
        let bal = economy::balance(&econ)?;
        if bal < store.price {
            return Err(format!("not enough points ({bal} / {})", store.price));
        }

        let purchase_id = economy::record_purchase(&econ, &entry, store.price)?;
        let source = format!("purchase:{entry}:{purchase_id}");
        economy::apply_points(&econ, -store.price, &format!("bought {}", store.title.clone().unwrap_or_else(|| entry.clone())), &source)?;
        if store.stock.is_some() {
            economy::record_sold(&econ, &entry)?;
        }
        let lines = execute_actions(&econ, &sched, Some(&app), &agent_dir, &store.actions, &format!("{source}:actions"));
        log_activity(&agent_dir, "store", "purchase", &entry);
        Ok(PurchaseResult {
            lines,
            balance: economy::balance(&econ)?,
        })
    })
    .await
    .map_err(|e| e.to_string())?
}

// ============================================================================
// Summary (drives the Today view)
// ============================================================================

#[derive(Serialize, Clone)]
pub struct DueInfo {
    pub occurrence: String,
    pub due: String,
    pub window_end: String,
}

#[derive(Serialize, Clone)]
pub struct RoutineCard {
    pub path: String,
    pub title: String,
    pub schedule: Option<String>,
    pub on_demand: bool,
    /// Why the routine cannot be started right now (cooldown/limit), if so.
    pub locked: Option<String>,
    pub current: Option<DueInfo>,
    pub next: Option<DueInfo>,
    pub in_progress: Option<String>,
    /// Audio scripts referenced by this routine (pages + actions) — drives
    /// the per-item prerender affordance.
    pub audio: Vec<String>,
}

/// A goal template's Today card: live day progress plus whether the
/// template carries a session body (with body → the card also offers
/// starting a session, whose completion marks progress; without → the
/// zero-friction log surface only).
#[derive(Serialize, Clone)]
pub struct GoalCard {
    /// Resolved template path (`tasks/<name>.js`) — the `goal_days` key.
    pub path: String,
    pub title: String,
    pub gtype: String,
    /// `count` goals tick one per log; `minutes` goals log an amount.
    pub unit: String,
    pub target: i64,
    pub today_count: i64,
    pub status: String,
    /// Whether the template has a (non-empty) module body.
    pub has_body: bool,
    /// Audio scripts referenced by the template (body + actions).
    pub audio: Vec<String>,
}

#[derive(Serialize, Clone)]
pub struct TaskCard {
    pub iid: String,
    pub title: String,
    pub template: String,
    pub deadline: Option<String>,
    pub status: String,
    /// Audio scripts referenced by the template (pages + actions).
    pub audio: Vec<String>,
}

#[derive(Serialize, Clone)]
pub struct StoreCard {
    pub path: String,
    pub title: String,
    pub description: Option<String>,
    pub price: i64,
    pub stock: Option<i64>,
    /// Audio scripts referenced by this entry's action.
    pub audio: Vec<String>,
}

/// One routine occurrence on the Today view's day timeline.
#[derive(Serialize, Clone)]
pub struct TimelineItem {
    /// Routine path (back-reference to the card list).
    pub container: String,
    pub title: String,
    pub occurrence: String,
    pub due: String,
    pub window_end: String,
    /// `pending | in_progress | completed | failed | lapsed | lapsed-exempt`
    pub status: String,
    /// Ad-hoc (on-demand) start rather than a scheduled fire — rendered as
    /// activity history, not as a timetable slot.
    pub adhoc: bool,
}

/// Script paths referenced by a container's JS body (quoted `.xml`
/// strings — [`format::script_srcs_in_body`]) and action lists, deduped —
/// the summary cards expose them so the UI can offer prerender without
/// starting anything.
fn container_audio(body: Option<&str>, action_lists: &[&[format::Action]]) -> Vec<String> {
    let mut srcs = body.map(format::script_srcs_in_body).unwrap_or_default();
    for actions in action_lists {
        let mut arefs = format::ActionRefs::default();
        format::collect_action_refs(actions, &mut arefs);
        srcs.extend(arefs.scripts);
    }
    srcs.sort();
    srcs.dedup();
    srcs
}

#[derive(Serialize)]
pub struct V2Summary {
    pub balance: i64,
    pub exemptions: Vec<economy::ExemptionRow>,
    pub pending: Vec<economy::PendingRow>,
    pub ledger: Vec<economy::LedgerRow>,
    pub routines: Vec<RoutineCard>,
    pub goals: Vec<GoalCard>,
    pub tasks: Vec<TaskCard>,
    pub store: Vec<StoreCard>,
    /// Routine occurrences overlapping today (local day) — the timeline.
    pub timeline: Vec<TimelineItem>,
}

#[tauri::command]
pub async fn v2_summary(state: State<'_, AppState>) -> Result<V2Summary, String> {
    let agent_dir = state.agent_dir.clone();
    let state_dir = state.state_dir.clone();
    tauri::async_runtime::spawn_blocking(move || v2_summary_core(&agent_dir, &state_dir))
        .await
        .map_err(|e| e.to_string())?
}

/// Core of `v2_summary`, split out so non-command callers share the exact
/// summary shape (`tm:data.today` — `js/ops.rs::data_today`).
pub(crate) fn v2_summary_core(agent_dir: &Path, state_dir: &Path) -> Result<V2Summary, String> {
    let sched = open(&state_dir.join("schedule.db"))?;
    let econ = open(&state_dir.join("economy.db"))?;
    let now = utc_now();
    let now_s = ts(now);
    let today = local_day(now);

        // Routines.
        let mut routines = Vec::new();
        // Titles for the timeline's occurrence → routine join.
        let mut titles: std::collections::HashMap<String, String> =
            std::collections::HashMap::new();
        for (rel, content) in list_v2_files(&agent_dir, "routines", &[".js", ".ts"]) {
            let Some(routine) = format::parse_routine(&content).0 else {
                continue;
            };
            titles.insert(rel.clone(), routine.title.clone());
            let query = |sql: &str, params: &[&dyn rusqlite::ToSql]| -> Option<DueInfo> {
                sched
                    .query_row(sql, params, |r| {
                        Ok(DueInfo {
                            occurrence: r.get(0)?,
                            due: r.get(1)?,
                            window_end: r.get(2)?,
                        })
                    })
                    .ok()
            };
            let current = query(
                "SELECT id, due, window_end FROM occurrences WHERE container = ?1 \
                 AND status = 'pending' AND due <= ?2 AND window_end > ?2 ORDER BY due DESC LIMIT 1",
                &[&rel, &now_s],
            );
            let next = query(
                "SELECT id, due, window_end FROM occurrences WHERE container = ?1 \
                 AND status = 'pending' AND due > ?2 ORDER BY due ASC LIMIT 1",
                &[&rel, &now_s],
            );
            let in_progress: Option<String> = sched
                .query_row(
                    "SELECT id FROM occurrences WHERE container = ?1 AND status = 'in_progress' \
                     ORDER BY started DESC LIMIT 1",
                    [&rel],
                    |r| r.get(0),
                )
                .ok();

            let mut locked = None;
            if routine.schedule.is_none() {
                if let Some(limit) = &routine.limit {
                    let completed: Vec<String> = {
                        let mut stmt = sched.prepare(
                            "SELECT resolved FROM occurrences WHERE container = ?1 \
                             AND status = 'completed' AND resolved IS NOT NULL",
                        ).map_err(|e| e.to_string())?;
                        let rows = stmt.query_map([&rel], |r| r.get(0)).map_err(|e| e.to_string())?;
                        rows.filter_map(Result::ok).collect()
                    };
                    let daily = completed
                        .iter()
                        .filter(|c| local_day(parse_ts(c)) == today)
                        .count();
                    if let Some(d) = limit.daily {
                        if daily >= d as usize {
                            locked = Some(format!("rewarded {daily}/{} today", d));
                        }
                    }
                    if locked.is_none() {
                        if let Some(t) = limit.total {
                            if completed.len() >= t as usize {
                                locked = Some(format!("total limit {}/{}", completed.len(), t));
                            }
                        }
                    }
                }
            }

            let on_demand = routine.schedule.is_none();
            routines.push(RoutineCard {
                path: rel,
                title: routine.title,
                schedule: routine.schedule,
                on_demand,
                locked,
                current,
                next,
                in_progress,
                audio: container_audio(Some(&routine.body), &[&routine.success, &routine.failure]),
            });
        }

        // Tasks + goal templates. One parse per template file feeds both
        // the instance cards' audio map and the goal cards. Goal days are
        // keyed by the resolved template path (templates may be bare
        // names or full `tasks/…js` paths — see `template_to_path`);
        // today's row is ensured so the card always shows live progress.
        let mut template_audio: std::collections::HashMap<String, Vec<String>> =
            std::collections::HashMap::new();
        let mut goals = Vec::new();
        for (rel, content) in list_v2_files(&agent_dir, "tasks", &[".js", ".ts"]) {
            let Some(t) = format::parse_task(&content).0 else {
                continue;
            };
            template_audio.insert(
                rel.clone(),
                container_audio(Some(&t.body), &[&t.success, &t.failure]),
            );
            if let Some(goal) = &t.goal {
                sched.execute(
                    "INSERT OR IGNORE INTO goal_days (template, day, count, status) VALUES (?1, ?2, 0, 'open')",
                    rusqlite::params![rel, today],
                ).map_err(|e| e.to_string())?;
                let (today_count, status): (i64, String) = sched.query_row(
                    "SELECT count, status FROM goal_days WHERE template = ?1 AND day = ?2",
                    rusqlite::params![rel, today],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                ).map_err(|e| e.to_string())?;
                // Derived before the literal: `t.title`/`t.body` move out
                // of `t` below.
                let unit = if goal.is_time() { "minutes" } else { "count" };
                let gtype = match goal.gtype {
                    format::GoalType::Max => "max",
                    format::GoalType::Min => "min",
                };
                let target = goal.target() as i64;
                let has_body = !t.body.trim().is_empty();
                goals.push(GoalCard {
                    path: rel,
                    title: t.title,
                    gtype: gtype.into(),
                    unit: unit.into(),
                    target,
                    today_count,
                    status,
                    has_body,
                    audio: container_audio(Some(&t.body), &[&t.success, &t.failure]),
                });
            }
        }
        let tasks = {
            let mut stmt = sched.prepare(
                "SELECT iid, title, template, deadline, status FROM task_instances \
                 WHERE status IN ('assigned', 'in_progress') ORDER BY assigned",
            ).map_err(|e| e.to_string())?;
            let rows = stmt.query_map([], |r| {
                let template: String = r.get(2)?;
                Ok(TaskCard {
                    iid: r.get(0)?,
                    title: r.get(1)?,
                    audio: template_audio
                        .get(&resolve_template(&agent_dir, &template)
                            .map(|(rel, _)| rel)
                            .unwrap_or_else(|_| format::template_to_path(&template)))
                        .cloned()
                        .unwrap_or_default(),
                    template,
                    deadline: r.get(3)?,
                    status: r.get(4)?,
                })
            }).map_err(|e| e.to_string())?;
            rows.filter_map(Result::ok).collect()
        };

        // Store.
        let mut store = Vec::new();
        for (rel, content) in list_v2_files(&agent_dir, "store", &[".json"]) {
            let Some(entry) = format::parse_store_entry(&content).0 else {
                continue;
            };
            let stock = match entry.stock {
                Some(initial) => economy::stock_for(&econ, &rel, initial, entry.restock.as_deref())?,
                None => None,
            };
            let title = entry.title.clone().unwrap_or_else(|| rel.clone());
            store.push(StoreCard {
                path: rel,
                title,
                description: entry.description,
                price: entry.price,
                stock,
                audio: container_audio(None, &[&entry.actions]),
            });
        }

        // Timeline: every routine occurrence whose window overlaps today's
        // local day (completed/lapsed history included — the timetable shows
        // the whole day, not just what's still open). Ad-hoc on-demand starts
        // ride along, flagged so the UI renders them as activity markers.
        let timeline = {
            use chrono::TimeZone;
            let day = chrono::NaiveDate::parse_from_str(&today, "%Y-%m-%d").ok();
            let (day_start, day_end) = day
                .map(|d| {
                    let s = chrono::Local
                        .from_local_datetime(&d.and_hms_opt(0, 0, 0).unwrap())
                        .single()
                        .map(|s| s.with_timezone(&chrono::Utc))
                        .unwrap_or_else(utc_now);
                    (s, s + chrono::Duration::days(1))
                })
                .unwrap_or((now - chrono::Duration::hours(12), now + chrono::Duration::hours(12)));
            let mut items: Vec<TimelineItem> = Vec::new();
            if let Ok(mut stmt) = sched.prepare(
                "SELECT container, due, window_end, status, id FROM occurrences \
                 WHERE kind = 'routine' AND due < ?1 AND window_end > ?2 \
                 ORDER BY due ASC, container ASC",
            ) {
                let rows = stmt.query_map(
                    rusqlite::params![ts(day_end), ts(day_start)],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, String>(3)?,
                            r.get::<_, String>(4)?,
                        ))
                    },
                );
                if let Ok(rows) = rows {
                    for (container, due, window_end, status, id) in rows.flatten() {
                        let title = titles
                            .get(&container)
                            .cloned()
                            .unwrap_or_else(|| container.clone());
                        let adhoc = id.contains(":adhoc:");
                        items.push(TimelineItem {
                            container,
                            title,
                            occurrence: id,
                            due,
                            window_end,
                            status,
                            adhoc,
                        });
                    }
                }
            }
            items
        };

        Ok(V2Summary {
            balance: economy::balance(&econ)?,
            exemptions: economy::active_exemptions(&econ)?,
            pending: economy::list_pending(&econ)?,
            ledger: economy::recent_ledger(&econ, 10)?,
            routines,
            goals,
            tasks,
            store,
            timeline,
        })
}

// ============================================================================
// Reconcile command + startup hook
// ============================================================================

#[tauri::command]
pub async fn reconcile_schedule(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
) -> Result<ReconcileReport, String> {
    let agent_dir = state.agent_dir.clone();
    let state_dir = state.state_dir.clone();
    let app_for_blocking = app.clone();
    let report = tauri::async_runtime::spawn_blocking(move || {
        reconcile_blocking(&agent_dir, &state_dir, Some(&app_for_blocking))
    })
    .await
    .map_err(|e| e.to_string())?;
    let _ = app.emit("v2-reconciled", &report);
    // Re-arm the Stage 5b agent wake-ups too: reconcile is the natural
    // heartbeat for it (the agent may have edited agent_wakes.json through
    // a fired action since the last pass). Best-effort, never fatal.
    crate::agent_wakes::reschedule(&app);
    Ok(report)
}

/// Fire-and-forget reconcile for app startup (never blocks setup).
pub fn spawn_reconcile(app: tauri::AppHandle) {
    use tauri::Manager;
    tauri::async_runtime::spawn(async move {
        let state = app.state::<AppState>();
        let agent_dir = state.agent_dir.clone();
        let state_dir = state.state_dir.clone();
        let app_for_blocking = app.clone();
        let report = tauri::async_runtime::spawn_blocking(move || {
            reconcile_blocking(&agent_dir, &state_dir, Some(&app_for_blocking))
        })
        .await;
        if let Ok(report) = report {
            let _ = app.emit("v2-reconciled", &report);
        }
        // Re-arm the Stage 5b agent wake-ups (see reconcile_schedule).
        crate::agent_wakes::reschedule(&app);
    });
}

// ============================================================================
// parse_v2_file (typed parse for the frontend)
// ============================================================================

#[derive(Serialize)]
pub struct DiagOut {
    pub severity: String,
    pub message: String,
    pub line: Option<usize>,
}

#[derive(Serialize)]
pub struct ParsedV2File {
    pub kind: String,
    pub diags: Vec<DiagOut>,
    pub routine: Option<format::Routine>,
    pub task: Option<format::TaskTemplate>,
    pub store: Option<format::StoreEntry>,
}

#[tauri::command]
pub fn parse_v2_file(path: String, state: State<'_, AppState>) -> Result<ParsedV2File, String> {
    let full = crate::bash::resolve_under(&state.agent_dir, &path)?;
    let content = std::fs::read_to_string(&full).map_err(|e| e.to_string())?;
    let to_out = |diags: Vec<format::Diag>| {
        diags
            .into_iter()
            .map(|d| DiagOut {
                severity: match d.severity {
                    format::Severity::Error => "error".into(),
                    format::Severity::Warning => "warning".into(),
                },
                message: d.message,
                line: d.line,
            })
            .collect()
    };
    let head = path.split('/').next().unwrap_or_default();
    match head {
        "routines" => {
            let (routine, diags) = format::parse_routine(&content);
            Ok(ParsedV2File {
                kind: "routine".into(),
                diags: to_out(diags),
                routine,
                task: None,
                store: None,
            })
        }
        "tasks" => {
            let (task, diags) = format::parse_task(&content);
            Ok(ParsedV2File {
                kind: "task".into(),
                diags: to_out(diags),
                routine: None,
                task,
                store: None,
            })
        }
        "store" => {
            let (store, diags) = format::parse_store_entry(&content);
            Ok(ParsedV2File {
                kind: "store".into(),
                diags: to_out(diags),
                routine: None,
                task: None,
                store,
            })
        }
        other => Err(format!(
            "`{other}` is not a v2 container directory (routines/, tasks/, store/)"
        )),
    }
}


// ============================================================================
// Upcoming reminders (drives OS notifications from the frontend)
// ============================================================================

#[derive(Serialize, Clone, Debug)]
pub struct UpcomingRun {
    pub occurrence: String,
    pub title: String,
    pub due: String,
}

/// Pending occurrences ordered by due time (for the reminder scheduler —
/// the frontend turns these into OS notifications, mirroring the v1
/// routine notifier).
#[tauri::command]
pub async fn v2_upcoming(state: State<'_, AppState>) -> Result<Vec<UpcomingRun>, String> {
    let agent_dir = state.agent_dir.clone();
    let state_dir = state.state_dir.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let sched = open(&state_dir.join("schedule.db"))?;
        let now_s = economy::now_ts();
        let rows: Vec<(String, String)> = sched
            .prepare(
                "SELECT id, container FROM occurrences                  WHERE status = 'pending' AND due > ?1 ORDER BY due ASC LIMIT 30",
            )
            .and_then(|mut stmt| {
                let rows = stmt.query_map(rusqlite::params![now_s], |r| {
                    Ok((r.get(0)?, r.get(1)?))
                })?;
                Ok(rows.filter_map(Result::ok).collect())
            })
            .map_err(|e| e.to_string())?;
        let mut out = Vec::new();
        for (occurrence, container) in rows {
            // Best-effort title from the routine file.
            let title = std::fs::read_to_string(agent_dir.join(&container))
                .ok()
                .and_then(|content| format::parse_routine(&content).0.map(|r| r.title))
                .filter(|t| !t.is_empty())
                .unwrap_or_else(|| container.clone());
            let due: String = occurrence.rsplit(':').next().map(String::from).unwrap_or_default();
            out.push(UpcomingRun {
                occurrence,
                title,
                due,
            });
        }
        Ok(out)
    })
    .await
    .map_err(|e| e.to_string())?
}

// ============================================================================
// Unit tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[allow(clippy::type_complexity)]
    fn env(
        files: &[(&str, &str)],
    ) -> (
        tempfile::TempDir,
        PathBuf,
        PathBuf,
        std::sync::MutexGuard<'static, ()>,
    ) {
        // Engine-clock readers serialize against tests that shift the
        // debug offset (see `debug_time::TEST_CLOCK`).
        let clock = crate::debug_time::lock_test_clock();
        let tmp = tempfile::tempdir().expect("tempdir");
        let agent = tmp.path().join("agent_data");
        let state = tmp.path().join("state");
        for (rel, content) in files {
            let p = agent.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, content).unwrap();
        }
        ensure_schema(&state.join("schedule.db")).expect("schedule schema");
        economy::ensure_schema(&state.join("economy.db")).expect("economy schema");
        (tmp, agent, state, clock)
    }

    /// A `max, count: 0` goal template (a prohibition), body-less — the
    /// zero-friction log surface.
    fn goal_task() -> String {
        "/*---\ntitle: No X\ngoal:\n  every: day\n  type: max\n  count: 0\nsuccess: { \"type\": \"points\", \"delta\": 5 }\nfailure: { \"type\": \"points\", \"delta\": -10 }\n---*/\n".to_string()
    }

    /// A `min, minutes: 40` goal template, body-less.
    fn time_goal_task() -> String {
        "/*---\ntitle: Practice\ngoal:\n  every: day\n  type: min\n  minutes: 40\nsuccess: { \"type\": \"points\", \"delta\": 5 }\nfailure: { \"type\": \"points\", \"delta\": -10 }\n---*/\n".to_string()
    }

    /// A `min, count: 3` goal template WITH a session body — completing
    /// runs marks progress.
    fn session_goal_task() -> String {
        "/*---\ntitle: Warmup\ngoal:\n  every: day\n  type: min\n  count: 3\nsuccess: { \"type\": \"points\", \"delta\": 5 }\nfailure: { \"type\": \"points\", \"delta\": -10 }\n---*/\nawait wait(\"1m\");\n".to_string()
    }

    #[test]
    fn reconcile_materializes_and_lapses_routines() {
        // Schedule: every minute, 1-minute window → guarantees a lapsed
        // pending occurrence within the lookback window.
        let routine = "/*---\ntitle: Drill\nschedule: * * * * *\ntimeframe: 1m\n\
                       success: { \"type\": \"points\", \"delta\": 15 }\n\
                       failure: { \"type\": \"points\", \"delta\": -5 }\n---*/\nawait wait(\"1m\");\n";
        let (tmp, agent, state, _clock) = env(&[("routines/drill.js", routine)]);
        // Pretend the routine has existed for two days (same content hash),
        // so the lookback materializes the missed fires of the past day.
        {
            let sched = open(&state.join("schedule.db")).unwrap();
            sched
                .execute(
                    "INSERT INTO containers (container, hash, first_seen) VALUES (?1, ?2, ?3)",
                    rusqlite::params![
                        "routines/drill.js",
                        crate::manifest::hash_bytes(routine.as_bytes()),
                        ts(utc_now() - chrono::Duration::days(2))
                    ],
                )
                .unwrap();
        }
        let report = reconcile_blocking(&agent, &state, None);
        assert!(report.materialized > 0, "materialized: {:?}", report);
        assert!(report.lapsed > 0, "lapsed: {:?}", report);
        // Failure fired exactly -5 points (all older windows lapsed once;
        // the ledger dedupes by source, and the near-term occurrence is
        // still pending or in-window).
        let econ = open(&state.join("economy.db")).unwrap();
        assert!(economy::balance(&econ).unwrap() <= 0, "failure points applied");
        drop(econ);
        // Reconcile again — idempotent (no double penalties). Close the
        // remaining pending occurrences first so a minute-boundary
        // rollover between the two runs can't lapse anything new (which
        // would make this test flaky near the top of a minute).
        let bal_after_first = {
            let econ = open(&state.join("economy.db")).unwrap();
            economy::balance(&econ).unwrap()
        };
        {
            let sched = open(&state.join("schedule.db")).unwrap();
            sched
                .execute("UPDATE occurrences SET status = 'completed' WHERE status = 'pending'", [])
                .unwrap();
        }
        let report2 = reconcile_blocking(&agent, &state, None);
        let econ = open(&state.join("economy.db")).unwrap();
        assert_eq!(economy::balance(&econ).unwrap(), bal_after_first, "second reconcile changed balance: {report2:?}");
        let _ = tmp;
    }

    #[test]
    fn new_routine_is_not_failed_retroactively() {
        // A routine the agent just wrote must not be punished for windows
        // that closed before the file existed — its first occurrence is
        // the next scheduled fire, not the missed past ones.
        let routine = "/*---\ntitle: Drill\nschedule: * * * * *\ntimeframe: 1m\n\
                       failure: { \"type\": \"points\", \"delta\": -5 }\n---*/\nawait wait(\"1m\");\n";
        let (tmp, agent, state, _clock) = env(&[("routines/drill.js", routine)]);
        let report = reconcile_blocking(&agent, &state, None);
        assert!(report.materialized > 0, "future fires materialized: {report:?}");
        assert_eq!(report.lapsed, 0, "no retro-failures for a new routine: {report:?}");
        let econ = open(&state.join("economy.db")).unwrap();
        assert_eq!(economy::balance(&econ).unwrap(), 0, "no failure points fired");
        let _ = tmp;
    }

    #[test]
    fn edited_routine_reschedules_without_retro_failures() {
        // Re-writing a routine (here: tightening the schedule) counts as
        // new content — the past of the NEW schedule is not punished either.
        let v1 = "/*---\ntitle: Drill\nschedule: 0 6 * * *\n---*/\nawait log(\"intro\");\n";
        let (tmp, agent, state, _clock) = env(&[("routines/drill.js", v1)]);
        reconcile_blocking(&agent, &state, None);
        let v2 = "/*---\ntitle: Drill\nschedule: * * * * *\ntimeframe: 1m\n\
                  failure: { \"type\": \"points\", \"delta\": -5 }\n---*/\nawait wait(\"1m\");\n";
        std::fs::write(agent.join("routines/drill.js"), v2).unwrap();
        let report = reconcile_blocking(&agent, &state, None);
        assert_eq!(report.lapsed, 0, "edit must not retro-fail: {report:?}");
        let econ = open(&state.join("economy.db")).unwrap();
        assert_eq!(economy::balance(&econ).unwrap(), 0);
        let _ = tmp;
    }

    #[test]
    fn goal_today_is_not_evaluated_by_reconcile() {
        // Today's row is materialized open; day-end evaluation is lazy —
        // only PAST days resolve in reconcile.
        let (tmp, agent, state, _clock) = env(&[("tasks/nox.js", &goal_task())]);
        let report = reconcile_blocking(&agent, &state, None);
        assert_eq!(report.goal_days_evaluated, 0, "today not evaluated");
        assert!(report.materialized >= 1, "today's row ensured: {report:?}");
        let sched = open(&state.join("schedule.db")).unwrap();
        let (count, status): (i64, String) = sched
            .query_row(
                "SELECT count, status FROM goal_days WHERE template = 'tasks/nox.js'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((count, status.as_str()), (0, "open"));
        let _ = tmp;
    }

    #[test]
    fn goal_max_breach_fires_failure_immediately() {
        let (tmp, agent, state, _clock) = env(&[("tasks/nox.js", &goal_task())]);
        let sched = open(&state.join("schedule.db")).unwrap();
        let econ = open(&state.join("economy.db")).unwrap();
        // One log on a max-0 goal breaches at log time.
        let res = goal_log_inner(&sched, &econ, None, &agent, "nox", None).unwrap();
        assert_eq!(res.count, 1);
        assert_eq!(res.status, "failed");
        assert_eq!(res.gtype, "max");
        assert_eq!(res.unit, "count");
        assert!(res.lines.iter().any(|l| l.contains("limit exceeded (1/0)")), "{:?}", res.lines);
        assert_eq!(economy::balance(&econ).unwrap(), -10, "failure fired at log time");
        // A second log changes nothing (the day is resolved).
        let res2 = goal_log_inner(&sched, &econ, None, &agent, "nox", None).unwrap();
        assert_eq!(res2.count, 2);
        assert_eq!(economy::balance(&econ).unwrap(), -10);
        let _ = tmp;
    }

    #[test]
    fn goal_past_day_evaluates_max_under_limit_success() {
        let (tmp, agent, state, _clock) = env(&[("tasks/nox.js", &goal_task())]);
        let sched = open(&state.join("schedule.db")).unwrap();
        let yesterday = local_day(utc_now() - chrono::Duration::days(1));
        sched
            .execute(
                "INSERT INTO goal_days (template, day, count, status) VALUES ('tasks/nox.js', ?1, 0, 'open')",
                [&yesterday],
            )
            .unwrap();
        drop(sched);
        let report = reconcile_blocking(&agent, &state, None);
        assert!(report.goal_days_evaluated >= 1);
        let econ = open(&state.join("economy.db")).unwrap();
        assert_eq!(economy::balance(&econ).unwrap(), 5, "success fired once");
        // Idempotent on re-reconcile.
        reconcile_blocking(&agent, &state, None);
        let econ = open(&state.join("economy.db")).unwrap();
        assert_eq!(economy::balance(&econ).unwrap(), 5);
        let _ = tmp;
    }

    #[test]
    fn goal_time_log_reaches_goal_and_fires_success() {
        let (tmp, agent, state, _clock) = env(&[("tasks/practice.js", &time_goal_task())]);
        let sched = open(&state.join("schedule.db")).unwrap();
        let econ = open(&state.join("economy.db")).unwrap();
        // 25 minutes: under the goal, day stays open, nothing fires.
        let res = goal_log_inner(&sched, &econ, None, &agent, "tasks/practice.js", Some(25))
            .unwrap();
        assert_eq!(res.count, 25);
        assert_eq!(res.target, 40);
        assert_eq!(res.unit, "minutes");
        assert_eq!(res.status, "open");
        assert_eq!(economy::balance(&econ).unwrap(), 0);
        // +15 more reaches 40 — success fires exactly once.
        let res = goal_log_inner(&sched, &econ, None, &agent, "tasks/practice.js", Some(15))
            .unwrap();
        assert_eq!(res.count, 40);
        assert_eq!(res.status, "success");
        assert_eq!(economy::balance(&econ).unwrap(), 5);
        // Logs past a resolved day change nothing.
        let res = goal_log_inner(&sched, &econ, None, &agent, "tasks/practice.js", Some(10))
            .unwrap();
        assert_eq!(res.count, 50);
        assert_eq!(economy::balance(&econ).unwrap(), 5);
        let _ = tmp;
    }

    #[test]
    fn goal_time_log_validates_amount() {
        let (tmp, agent, state, _clock) = env(&[("tasks/practice.js", &time_goal_task())]);
        let sched = open(&state.join("schedule.db")).unwrap();
        let econ = open(&state.join("economy.db")).unwrap();
        let err = goal_log_inner(&sched, &econ, None, &agent, "tasks/practice.js", None)
            .unwrap_err();
        assert!(err.contains("logs minutes"), "{err}");
        assert!(goal_log_inner(&sched, &econ, None, &agent, "tasks/practice.js", Some(0)).is_err());
        assert!(goal_log_inner(&sched, &econ, None, &agent, "tasks/practice.js", Some(2000)).is_err());
        // Nothing was logged.
        let (count,): (i64,) = sched
            .query_row(
                "SELECT COALESCE(SUM(count), 0) FROM goal_days WHERE template = 'tasks/practice.js'",
                [],
                |r| Ok((r.get(0)?,)),
            )
            .unwrap();
        assert_eq!(count, 0);
        let _ = tmp;
    }

    #[test]
    fn goal_count_log_rejects_amount() {
        let (tmp, agent, state, _clock) = env(&[("tasks/nox.js", &goal_task())]);
        let sched = open(&state.join("schedule.db")).unwrap();
        let econ = open(&state.join("economy.db")).unwrap();
        let err = goal_log_inner(&sched, &econ, None, &agent, "tasks/nox.js", Some(5))
            .unwrap_err();
        assert!(err.contains("no amount expected"), "{err}");
        let _ = tmp;
    }

    #[test]
    fn goal_log_on_a_plain_template_is_rejected() {
        let (tmp, agent, state, _clock) =
            env(&[("tasks/plain.js", "/*---\ntitle: Plain\n---*/\nawait wait(\"1m\");\n")]);
        let sched = open(&state.join("schedule.db")).unwrap();
        let econ = open(&state.join("economy.db")).unwrap();
        let err = goal_log_inner(&sched, &econ, None, &agent, "plain", None).unwrap_err();
        assert!(err.contains("sets no `goal`"), "{err}");
        let _ = tmp;
    }

    /// The zero-friction invariant: logging a body-less goal template
    /// creates no task instance and starts no session — the button is the
    /// whole surface.
    #[test]
    fn zero_friction_goal_log_creates_no_session() {
        let (tmp, agent, state, _clock) = env(&[("tasks/nox.js", &goal_task())]);
        let sched = open(&state.join("schedule.db")).unwrap();
        let econ = open(&state.join("economy.db")).unwrap();
        goal_log_inner(&sched, &econ, None, &agent, "nox", None).unwrap();
        let instances: i64 = sched
            .query_row("SELECT COUNT(*) FROM task_instances", [], |r| r.get(0))
            .unwrap();
        assert_eq!(instances, 0, "logging must not assign an instance");
        let _ = tmp;
    }

    #[test]
    fn goal_time_past_day_under_goal_fails() {
        let (tmp, agent, state, _clock) = env(&[("tasks/practice.js", &time_goal_task())]);
        let sched = open(&state.join("schedule.db")).unwrap();
        let yesterday = local_day(utc_now() - chrono::Duration::days(1));
        // 25 of 40 minutes — fails at day-end like an unreached `min`.
        sched
            .execute(
                "INSERT INTO goal_days (template, day, count, status) VALUES ('tasks/practice.js', ?1, 25, 'open')",
                [&yesterday],
            )
            .unwrap();
        drop(sched);
        let report = reconcile_blocking(&agent, &state, None);
        assert!(report.goal_days_evaluated >= 1);
        let econ = open(&state.join("economy.db")).unwrap();
        assert_eq!(economy::balance(&econ).unwrap(), -10, "25/40 min fails at day end");
        let _ = tmp;
    }

    /// A goal template WITH a body: completing sessions marks progress —
    /// count goals +1 per completed run, and the third completion reaches
    /// the target and fires the goal's success actions.
    #[test]
    fn session_completion_marks_count_goal_progress() {
        let (tmp, agent, state, _clock) = env(&[("tasks/warmup.js", &session_goal_task())]);
        for i in 0..3 {
            let (sched, econ) = (
                open(&state.join("schedule.db")).unwrap(),
                open(&state.join("economy.db")).unwrap(),
            );
            let iid = format!("task:warmup:{i}");
            sched
                .execute(
                    "INSERT INTO task_instances (iid, template, title, assigned) \
                     VALUES (?1, 'warmup', 'Warmup', ?2)",
                    rusqlite::params![iid, ts(utc_now())],
                )
                .unwrap();
            drop(sched);
            drop(econ);
            finish_run_inner(&agent, &state, None, &iid).unwrap();
        }
        let sched = open(&state.join("schedule.db")).unwrap();
        let (count, status): (i64, String) = sched
            .query_row(
                "SELECT count, status FROM goal_days WHERE template = 'tasks/warmup.js'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(count, 3, "one per completed run");
        assert_eq!(status, "success", "reaching the target resolved the day");
        let econ = open(&state.join("economy.db")).unwrap();
        // Goal success (+5) fired once; the template's own success actions
        // fired per instance (+0 here — the template's success list is
        // empty in this fixture, so only the goal's +5 lands... the goal
        // block carries success +5; the task's `success:` is the same
        // list, +5 per instance too).
        assert_eq!(economy::balance(&econ).unwrap(), 20, "3 × task success (+5) + goal success (+5)");
        let _ = tmp;
    }

    /// Minutes goals accumulate elapsed run minutes on completion
    /// (`resolved − started`, clamped 1..=1440).
    #[test]
    fn session_completion_marks_minutes_goal_progress() {
        let task = "/*---\ntitle: Practice\ngoal:\n  every: day\n  type: min\n  minutes: 40\n\
                    success: { \"type\": \"points\", \"delta\": 5 }\nfailure: { \"type\": \"points\", \"delta\": -10 }\n---*/\nawait wait(\"25m\");\n";
        let (tmp, agent, state, _clock) = env(&[("tasks/practice.js", task)]);
        let sched = open(&state.join("schedule.db")).unwrap();
        // A run started 50 minutes ago and just finished → +50 minutes,
        // which reaches the 40-minute goal at once.
        sched
            .execute(
                "INSERT INTO task_instances (iid, template, title, assigned, started, status) \
                 VALUES ('task:practice:1', 'practice', 'Practice', ?1, ?1, 'in_progress')",
                rusqlite::params![ts(utc_now() - chrono::Duration::minutes(50))],
            )
            .unwrap();
        drop(sched);
        let outcome = finish_run_inner(&agent, &state, None, "task:practice:1").unwrap();
        assert!(
            outcome.lines.iter().any(|l| l.contains("goal reached")),
            "{:?}",
            outcome.lines
        );
        let sched = open(&state.join("schedule.db")).unwrap();
        let (count, status): (i64, String) = sched
            .query_row(
                "SELECT count, status FROM goal_days WHERE template = 'tasks/practice.js'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(count, 50, "elapsed minutes landed");
        assert_eq!(status, "success");
        let econ = open(&state.join("economy.db")).unwrap();
        assert_eq!(economy::balance(&econ).unwrap(), 10, "task success + goal success");
        let _ = tmp;
    }

    /// A short session still counts one minute (the clamp's floor) — the
    /// session surface must mark *something* for a minutes goal.
    #[test]
    fn session_completion_minutes_clamp_to_one() {
        let (tmp, agent, state, _clock) = env(&[("tasks/practice.js", &time_goal_task())]);
        let sched = open(&state.join("schedule.db")).unwrap();
        sched
            .execute(
                "INSERT INTO task_instances (iid, template, title, assigned, status) \
                 VALUES ('task:practice:quick', 'practice', 'Practice', ?1, 'in_progress')",
                rusqlite::params![ts(utc_now() - chrono::Duration::seconds(30))],
            )
            .unwrap();
        drop(sched);
        finish_run_inner(&agent, &state, None, "task:practice:quick").unwrap();
        let sched = open(&state.join("schedule.db")).unwrap();
        let (count, _): (i64, String) = sched
            .query_row(
                "SELECT count, status FROM goal_days WHERE template = 'tasks/practice.js'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(count, 1, "sub-minute run counts one minute");
        let _ = tmp;
    }

    /// Run-context vars for a goal template carry goal-day semantics:
    /// `streak` walks `goal_days` (`exempt` neutral), `today_count` is
    /// the live day total.
    #[test]
    fn run_context_carries_goal_day_streak() {
        let (tmp, agent, state, _clock) = env(&[("tasks/nox.js", &goal_task())]);
        {
            let sched = open(&state.join("schedule.db")).unwrap();
            let today = local_day(utc_now());
            let day = |back: i64| local_day(utc_now() - chrono::Duration::days(back));
            // newest → oldest: success, success, exempt (neutral), failed, success.
            for (back, status) in [(0, "success"), (1, "success"), (2, "exempt"), (3, "failed"), (4, "success")] {
                sched
                    .execute(
                        "INSERT INTO goal_days (template, day, count, status) VALUES ('tasks/nox.js', ?1, 0, ?2)",
                        rusqlite::params![day(back), status],
                    )
                    .unwrap();
            }
            // today_count comes from today's row (count 2 here).
            sched
                .execute(
                    "UPDATE goal_days SET count = 2 WHERE template = 'tasks/nox.js' AND day = ?1",
                    [&today],
                )
                .unwrap();
        }
        let sched = open(&state.join("schedule.db")).unwrap();
        let econ = open(&state.join("economy.db")).unwrap();
        let vars = build_run_context(&sched, &econ, &agent, &state, Some(("task", "nox")));
        assert_eq!(vars.get("streak").and_then(|v| v.as_i64()), Some(2), "exempt is streak-neutral: {vars:?}");
        // Longest all-success run: [day-4]=1 and [day-1, day-0]=2 — the
        // exempt day neither breaks nor counts.
        assert_eq!(vars.get("best_streak").and_then(|v| v.as_i64()), Some(2), "{vars:?}");
        assert_eq!(vars.get("today_count").and_then(|v| v.as_i64()), Some(2), "{vars:?}");
        let _ = tmp;
    }

    #[test]
    fn task_timeout_escalates_then_fails() {
        let task = "/*---\ntitle: Check\n\
                    timeouts: [{ \"after\": \"1s\", \"action\": { \"type\": \"points\", \"delta\": -5 } }]\n\
                    max_timeout: 1m\n\
                    success: { \"type\": \"points\", \"delta\": 10 }\n\
                    failure: { \"type\": \"points\", \"delta\": -20 }\n---*/\nawait wait(\"1m\");\n";
        let (tmp, agent, state, _clock) = env(&[("tasks/check.js", task)]);
        let sched = open(&state.join("schedule.db")).unwrap();
        let assigned = ts(utc_now() - chrono::Duration::minutes(5));
        sched
            .execute(
                "INSERT INTO task_instances (iid, template, title, assigned, deadline, max_timeout, timeouts_json) \
                 VALUES ('task:check:t1', 'check', 'Check', ?1, ?1, ?1, \
                 '[{\"after_secs\":1,\"actions\":[{\"type\":\"points\",\"delta\":-5}]}]')",
                [&assigned],
            )
            .unwrap();
        drop(sched);
        let report = reconcile_blocking(&agent, &state, None);
        assert_eq!(report.tasks_failed, 1);
        let econ = open(&state.join("economy.db")).unwrap();
        // Timeout -5 AND failure -20 both fired.
        assert_eq!(economy::balance(&econ).unwrap(), -25);
        // Idempotent.
        reconcile_blocking(&agent, &state, None);
        let econ = open(&state.join("economy.db")).unwrap();
        assert_eq!(economy::balance(&econ).unwrap(), -25);
        let _ = tmp;
    }

    #[test]
    fn exemption_suppresses_failure_and_marks_the_day_exempt() {
        let (tmp, agent, state, _clock) = env(&[("tasks/nox.js", &goal_task())]);
        let econ = open(&state.join("economy.db")).unwrap();
        economy::grant_exemption(
            &econ,
            "tasks",
            &economy::ts_at(utc_now() + chrono::Duration::hours(1)),
        )
        .unwrap();
        drop(econ);
        let sched = open(&state.join("schedule.db")).unwrap();
        let yesterday = local_day(utc_now() - chrono::Duration::days(1));
        // count 3 over target 0 → would fail without the exemption.
        sched
            .execute(
                "INSERT INTO goal_days (template, day, count, status) VALUES ('tasks/nox.js', ?1, 3, 'open')",
                [&yesterday],
            )
            .unwrap();
        drop(sched);
        let report = reconcile_blocking(&agent, &state, None);
        assert!(report.lines.iter().any(|l| l.contains("exempt")));
        let econ = open(&state.join("economy.db")).unwrap();
        assert_eq!(economy::balance(&econ).unwrap(), 0, "failure suppressed");
        // Streak protection: the day resolved `exempt`, not `failed`.
        let sched = open(&state.join("schedule.db")).unwrap();
        let status: String = sched
            .query_row(
                "SELECT status FROM goal_days WHERE template = 'tasks/nox.js' AND day = ?1",
                [&yesterday],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(status, "exempt");
        let _ = tmp;
    }

    #[test]
    fn agent_action_skips_gracefully_without_runtime() {
        // No Tauri runtime in unit tests (`agent::runtime()` is unbound) —
        // the action must degrade to a log line, never fail the executor.
        let line = execute_action(
            &Connection::open_in_memory().unwrap(),
            &Connection::open_in_memory().unwrap(),
            None,
            Path::new("/nonexistent"),
            &Action::Agent {
                message: "follow up".into(),
            },
            "test:source:0",
        );
        assert!(line.contains("agent wake skipped"), "{line}");
    }

    #[test]
    fn agent_action_fires_once_per_occurrence() {
        // A routine whose failure wakes the agent: the wake must fire exactly
        // once for the lapsed occurrence, and a re-reconcile must not repeat
        // it (mark-before-fire gating — same guarantee class as `notification`).
        let routine = "/*---\ntitle: Drill\nschedule: @daily\ntimeframe: 1h\n\
                       failure: { \"type\": \"agent\", \"message\": \"Drill lapsed — follow up with the user.\" }\n---*/\nawait wait(\"1h\");\n";
        let (tmp, agent, state, _clock) = env(&[("routines/drill.js", routine)]);
        // One occurrence whose window already closed.
        {
            let sched = open(&state.join("schedule.db")).unwrap();
            let past = ts(utc_now() - chrono::Duration::hours(2));
            sched
                .execute(
                    "INSERT INTO occurrences (id, kind, container, due, window_end, status, created) \
                     VALUES (?1, 'routine', 'routines/drill.js', ?2, ?2, 'pending', ?2)",
                    rusqlite::params!["routine:routines/drill.js:past", past],
                )
                .unwrap();
        }
        let report = reconcile_blocking(&agent, &state, None);
        assert_eq!(report.lapsed, 1, "{report:?}");
        let wakes: Vec<&String> = report
            .lines
            .iter()
            .filter(|l| l.contains("agent wake"))
            .collect();
        assert_eq!(wakes.len(), 1, "exactly one wake per occurrence: {report:?}");
        assert!(wakes[0].contains("skipped"), "no runtime in tests: {wakes:?}");

        // Re-reconcile: the occurrence is marked lapsed — no second wake.
        let report2 = reconcile_blocking(&agent, &state, None);
        assert_eq!(report2.lapsed, 0, "{report2:?}");
        assert!(
            !report2
                .lines
                .iter()
                .any(|l| l.contains("agent wake")),
            "no repeat wake: {report2:?}"
        );
        let _ = tmp;
    }

    #[test]
    fn start_run_returns_body_and_vars() {
        // v2_start_run's core hands the frontend the raw JS body (verbatim)
        // and the run-context vars alongside the occurrence info.
        let routine = "/*---\ntitle: Drill\nschedule: 0 8 * * *\n---*/\nawait wait(\"45m\");\n";
        let task = "/*---\ntitle: Check\n---*/\nawait audio(\"hypnos/x.xml\");\n";
        let (tmp, agent, state, _clock) = env(&[
            ("routines/drill.js", routine),
            ("tasks/check.js", task),
        ]);
        {
            let sched = open(&state.join("schedule.db")).unwrap();
            sched
                .execute(
                    "INSERT INTO task_instances (iid, template, title, assigned) \
                     VALUES ('t1', 'check', 'Check', ?1)",
                    [&ts(utc_now())],
                )
                .unwrap();
        }

        // Routine: body is byte-exact; vars carry the engine variables.
        let run = start_run_inner(&agent, &state, "routine", "routines/drill.js", None).unwrap();
        assert_eq!(run.kind, "routine");
        assert_eq!(run.title, "Drill");
        assert_eq!(run.body, "await wait(\"45m\");\n");
        assert!(run.routine.is_some());
        for key in ["weekday", "hour", "points", "locked", "streak", "done", "fails"] {
            assert!(run.vars.contains_key(key), "vars missing `{key}`: {:?}", run.vars);
        }

        // Task instance: same contract, task-targeted stats.
        let trun = start_run_inner(&agent, &state, "task", "t1", None).unwrap();
        assert_eq!(trun.kind, "task");
        assert_eq!(trun.title, "Check");
        assert_eq!(trun.body, "await audio(\"hypnos/x.xml\");\n");
        assert!(trun.task.is_some());
        assert!(trun.vars.contains_key("done"));
        let _ = tmp;
    }

    /// A scheduled routine whose window lapsed: reconcile fires the
    /// failure side, and a late finish must NOT flip it to completed or
    /// fire success on top (FORMAT.md §4.1 — success and failure can
    /// never both fire for one occurrence).
    #[test]
    fn finish_after_reconcile_lapse_does_not_fire_success() {
        let routine = "/*---\ntitle: Drill\nschedule: @daily\ntimeframe: 1h\n\
                       success: { \"type\": \"points\", \"delta\": 10 }\n\
                       failure: { \"type\": \"points\", \"delta\": -20 }\n---*/\nawait wait(\"10m\");\n";
        let (tmp, agent, state, _clock) = env(&[("routines/drill.js", routine)]);
        {
            let sched = open(&state.join("schedule.db")).unwrap();
            let past = ts(utc_now() - chrono::Duration::hours(2));
            sched
                .execute(
                    "INSERT INTO occurrences (id, kind, container, due, window_end, status, created, started) \
                     VALUES (?1, 'routine', 'routines/drill.js', ?2, ?2, 'in_progress', ?2, ?2)",
                    rusqlite::params!["routine:routines/drill.js:past", past],
                )
                .unwrap();
        }
        let report = reconcile_blocking(&agent, &state, None);
        assert_eq!(report.lapsed, 1, "{report:?}");

        // The finding's exact scenario: failure already fired (-20)…
        {
            let econ = open(&state.join("economy.db")).unwrap();
            assert_eq!(economy::balance(&econ).unwrap(), -20, "failure fired once");
        }
        // …and the late finish is ignored — no success on top.
        let outcome = finish_run_inner(&agent, &state, None, "routine:routines/drill.js:past").unwrap();
        assert!(
            outcome.lines.iter().any(|l| l.contains("completion ignored")),
            "{:?}",
            outcome.lines
        );
        {
            let sched = open(&state.join("schedule.db")).unwrap();
            let status: String = sched
                .query_row(
                    "SELECT status FROM occurrences WHERE id = 'routine:routines/drill.js:past'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(status, "lapsed", "lapse verdict must survive the finish");
            let econ = open(&state.join("economy.db")).unwrap();
            assert_eq!(economy::balance(&econ).unwrap(), -20, "success must not fire after the lapse");
        }
        let _ = tmp;
    }

    /// Window already ended but reconcile has not run yet: the finish is
    /// still ignored (the occurrence stays open so the next reconcile
    /// lapses it and fires the failure side exactly once).
    #[test]
    fn finish_after_window_before_reconcile_is_ignored() {
        let routine = "/*---\ntitle: Drill\nschedule: @daily\ntimeframe: 1h\n\
                       success: { \"type\": \"points\", \"delta\": 10 }\n---*/\nawait wait(\"10m\");\n";
        let (tmp, agent, state, _clock) = env(&[("routines/drill.js", routine)]);
        {
            let sched = open(&state.join("schedule.db")).unwrap();
            let started = ts(utc_now() - chrono::Duration::hours(2));
            let window_end = ts(utc_now() - chrono::Duration::minutes(5));
            sched
                .execute(
                    "INSERT INTO occurrences (id, kind, container, due, window_end, status, created, started) \
                     VALUES (?1, 'routine', 'routines/drill.js', ?2, ?3, 'in_progress', ?2, ?2)",
                    rusqlite::params!["routine:routines/drill.js:late", started, window_end],
                )
                .unwrap();
        }
        let outcome = finish_run_inner(&agent, &state, None, "routine:routines/drill.js:late").unwrap();
        assert!(
            outcome.lines.iter().any(|l| l.contains("completion ignored")),
            "{:?}",
            outcome.lines
        );
        {
            let sched = open(&state.join("schedule.db")).unwrap();
            let status: String = sched
                .query_row(
                    "SELECT status FROM occurrences WHERE id = 'routine:routines/drill.js:late'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(status, "in_progress", "left open for reconcile to lapse");
            let econ = open(&state.join("economy.db")).unwrap();
            assert_eq!(economy::balance(&econ).unwrap(), 0, "no success fired");
        }
        let _ = tmp;
    }

    /// Happy path: a run finished inside its window completes, fires the
    /// success actions once, and a second finish is a no-op.
    #[test]
    fn finish_in_window_completes_and_fires_success_once() {
        let routine = "/*---\ntitle: Drill\nschedule: 0 8 * * *\n\
                       success: { \"type\": \"points\", \"delta\": 10 }\n---*/\nawait wait(\"45m\");\n";
        let (tmp, agent, state, _clock) = env(&[("routines/drill.js", routine)]);
        let run = start_run_inner(&agent, &state, "routine", "routines/drill.js", None).unwrap();
        let outcome = finish_run_inner(&agent, &state, None, &run.run_id).unwrap();
        assert!(
            outcome.lines.iter().any(|l| l.contains("points +10")),
            "{:?}",
            outcome.lines
        );
        {
            let sched = open(&state.join("schedule.db")).unwrap();
            let (status, resolved): (String, Option<String>) = sched
                .query_row(
                    "SELECT status, resolved FROM occurrences WHERE id = ?1",
                    [&run.run_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!(status, "completed");
            assert!(resolved.is_some(), "resolution time recorded");
        }
        // A repeat finish cannot re-fire success (status guard).
        let again = finish_run_inner(&agent, &state, None, &run.run_id).unwrap();
        assert!(
            again.lines.iter().any(|l| l.contains("completion ignored")),
            "{:?}",
            again.lines
        );
        let econ = open(&state.join("economy.db")).unwrap();
        assert_eq!(economy::balance(&econ).unwrap(), 10, "success fired exactly once");
        let _ = tmp;
    }

    /// Task instances: same guard — a finish past the hard deadline (or
    /// for an already-resolved instance) is ignored; an open instance
    /// inside its deadline completes.
    #[test]
    fn finish_task_respects_deadline_and_status() {
        let task = "/*---\ntitle: Check\n\
                    success: { \"type\": \"points\", \"delta\": 10 }\n---*/\nawait wait(\"1m\");\n";
        let (tmp, agent, state, _clock) = env(&[("tasks/check.js", task)]);
        {
            let sched = open(&state.join("schedule.db")).unwrap();
            let past = ts(utc_now() - chrono::Duration::minutes(5));
            sched
                .execute(
                    "INSERT INTO task_instances (iid, template, title, assigned, deadline, timeouts_json, status) \
                     VALUES ('task:check:late', 'check', 'Check', ?1, ?1, '[]', 'in_progress')",
                    [&past],
                )
                .unwrap();
            let future = ts(utc_now() + chrono::Duration::hours(1));
            sched
                .execute(
                    "INSERT INTO task_instances (iid, template, title, assigned, deadline, timeouts_json, status) \
                     VALUES ('task:check:open', 'check', 'Check', ?1, ?1, '[]', 'in_progress')",
                    [&future],
                )
                .unwrap();
        }

        // Past deadline → ignored, stays open for reconcile to fail.
        let late = finish_run_inner(&agent, &state, None, "task:check:late").unwrap();
        assert!(
            late.lines.iter().any(|l| l.contains("completion ignored")),
            "{:?}",
            late.lines
        );
        // Open instance → completes and fires success.
        let done = finish_run_inner(&agent, &state, None, "task:check:open").unwrap();
        assert!(
            done.lines.iter().any(|l| l.contains("points +10")),
            "{:?}",
            done.lines
        );
        {
            let sched = open(&state.join("schedule.db")).unwrap();
            let late_status: String = sched
                .query_row("SELECT status FROM task_instances WHERE iid = 'task:check:late'", [], |r| r.get(0))
                .unwrap();
            assert_eq!(late_status, "in_progress", "deadline verdict unchanged by the finish");
            let open_status: String = sched
                .query_row("SELECT status FROM task_instances WHERE iid = 'task:check:open'", [], |r| r.get(0))
                .unwrap();
            assert_eq!(open_status, "completed");
            let econ = open(&state.join("economy.db")).unwrap();
            assert_eq!(economy::balance(&econ).unwrap(), 10, "only the in-deadline success fired");
        }
        let _ = tmp;
    }

    /// Chat task embeds: the read-only lookup returns the template's title
    /// without creating anything; assigning picks up an already-open
    /// instance (path or bare href forms) and otherwise assigns a fresh
    /// one — and a second assign after completion creates a NEW instance
    /// rather than colliding with the completed one.
    #[test]
    fn resolve_task_instance_finds_assigns_and_reassigns() {
        let task = "/*---\ntitle: Dishes\n\
                    success: { \"type\": \"points\", \"delta\": 5 }\n---*/\nawait wait(\"1m\");\n";
        let (tmp, agent, state, _clock) = env(&[("tasks/dishes.js", task)]);

        // Read-only: no instance exists → title from the template, no row.
        let info = resolve_task_instance_inner(&agent, &state, "tasks/dishes.js", false).unwrap();
        assert_eq!(info.title, "Dishes");
        assert!(info.iid.is_none());
        {
            let sched = open(&state.join("schedule.db")).unwrap();
            let n: i64 = sched
                .query_row("SELECT COUNT(*) FROM task_instances", [], |r| r.get(0))
                .unwrap();
            assert_eq!(n, 0, "read-only lookup must not assign");
        }

        // Assign: creates an instance from the path form of the href.
        let assigned =
            resolve_task_instance_inner(&agent, &state, "tasks/dishes.js", true).unwrap();
        assert_eq!(assigned.title, "Dishes");
        let iid = assigned.iid.expect("assigned");

        // An existing open instance is found via the bare-name form too.
        let again =
            resolve_task_instance_inner(&agent, &state, "dishes", true).unwrap();
        assert_eq!(again.iid.as_deref(), Some(iid.as_str()), "reused the open instance");

        // Complete it; a further assign must get a FRESH instance (a
        // constant source would collide with the completed row).
        finish_run_inner(&agent, &state, None, &iid).unwrap();
        let restarted =
            resolve_task_instance_inner(&agent, &state, "tasks/dishes.js", true).unwrap();
        let iid2 = restarted.iid.expect("re-assigned");
        assert_ne!(iid, iid2, "a completed embed must assign a fresh instance");
        let _ = tmp;
    }

    /// The `js {src}` action: fire-and-forget program start. With no app
    /// runtime (this test's world — unit tests never own a Tauri
    /// `AppHandle`) the action must SKIP with a clear line, never panic
    /// and never start anything.
    #[test]
    fn js_action_without_an_app_runtime_skips_cleanly() {
        let program = "/*---\ntitle: Night check\n---*/\nconst x = 1;\n";
        let (tmp, agent, state, _clock) = env(&[("js/night-check.js", program)]);
        let sched = open(&state.join("schedule.db")).unwrap();
        let econ = open(&state.join("economy.db")).unwrap();
        let line = execute_action(
            &econ,
            &sched,
            None,
            &agent,
            &Action::Js { src: "js/night-check.js".into() },
            "test:0",
        );
        assert!(line.contains("program skipped"), "{line}");
        // Nothing started (no js runtime exists here), nothing logged as
        // a program start.
        let conn = rusqlite::Connection::open(agent.join("activity.db")).unwrap();
        let starts: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM activity WHERE feature = 'program' AND action = 'start'",
                [],
                |r| r.get(0),
            )
            .unwrap_or(0);
        assert_eq!(starts, 0, "no start line without a runtime");
        let _ = tmp;
    }

    /// The full program start path (the `js` builtin's core, headless):
    /// parses the file, mints a `program:…` run id, stamps the activity
    /// log, and hands back the view the caller watches settle with.
    #[test]
    fn start_program_runs_on_demand() {
        let program = "/*---\ntitle: Night check\n---*/\nconst x = 1;\n";
        let (tmp, agent, state, _clock) = env(&[("js/night-check.js", program)]);
        let sched = open(&state.join("schedule.db")).unwrap();
        let econ = open(&state.join("economy.db")).unwrap();
        let rt = crate::js::Runtime::new_headless(tmp.path().to_path_buf());
        let view = start_program(
            &agent,
            &state,
            &sched,
            &econ,
            &rt,
            crate::js::ops::RunMode::Headless,
            "js/night-check.js",
        )
        .unwrap();
        assert_eq!(view.kind, "program");
        assert_eq!(view.title, "Night check");
        assert!(view.run_id.starts_with("program:js/night-check.js:"), "{}", view.run_id);
        // The start landed in activity with the program feature.
        let conn = rusqlite::Connection::open(agent.join("activity.db")).unwrap();
        let starts: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM activity WHERE feature = 'program' AND action = 'start'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(starts, 1);
        let _ = tmp;
    }
}
