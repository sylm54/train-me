/**
 * v2 engine frontend bindings (FORMAT.md).
 *
 * Types mirror the serde output of `src-tauri/src/format.rs` +
 * `schedule.rs` / `economy.rs` exactly. All parsing happens in the Rust
 * parser — the frontend only consumes typed results, never re-parses.
 */

import { invoke } from "@tauri-apps/api/core";

// ── Parsed containers (format.rs) ──────────────────────────────────────────

export type Scope = "routines" | "tasks" | "all";

export type Action =
  | { type: "points"; delta: number }
  | { type: "task"; template: string }
  | { type: "script"; src: string }
  | { type: "js"; src: string }
  | { type: "notification"; text: string }
  | { type: "exemption"; duration_secs: number; scope: Scope }
  | { type: "agent"; message: string }
  | { type: "roulette"; outcomes: { weight: number; action: Action }[] };

export interface Limit {
  daily: number | null;
  total: number | null;
}

export interface Routine {
  title: string;
  schedule: string | null;
  timeframe_secs: number | null;
  cooldown_secs: number | null;
  limit: Limit | null;
  success: Action[];
  failure: Action[];
  /** The raw JS body (everything after the front-matter closer, verbatim). */
  body: string;
}

/** A daily goal carried by a task template (`goal:` front-matter). */
export interface Goal {
  every: "day";
  /** `min` = reach the target; `max` = stay under it. */
  gtype: "min" | "max";
  /** Count goals tick one per log / completed run. */
  count: number | null;
  /** Set (instead of `count`) when the goal logs minutes. */
  minutes: number | null;
}

export interface TaskTemplate {
  title: string;
  description: string | null;
  timeframe_secs: number | null;
  timeouts: { after_secs: number; actions: Action[] }[];
  max_timeout_secs: number | null;
  /** Present when the template is a goal template. */
  goal: Goal | null;
  success: Action[];
  failure: Action[];
  /** The raw JS body (everything after the front-matter closer, verbatim).
   * Empty for body-less goal templates — the zero-friction log surface. */
  body: string;
}

// ── Engine results (schedule.rs / economy.rs) ─────────────────────────────

/**
 * The slim `v2_start_run` result: the run starts Rust-side (one worker
 * thread in the js runtime); the body/vars never cross to the webview —
 * the session view attaches through the `tm-*` event stream.
 */
export interface RunStart {
  run_id: string;
  title: string;
  kind: "routine" | "task";
}

export interface RunOutcome {
  lines: string[];
  balance: number;
}

export interface GoalLogResult {
  /** The day's total, in the goal's unit. */
  count: number;
  target: number;
  gtype: "min" | "max";
  /** `count` goals tick one per log; `minutes` goals log an amount. */
  unit: "count" | "minutes";
  status: string;
  title: string;
  lines: string[];
  balance: number;
}

export interface DueInfo {
  occurrence: string;
  due: string;
  window_end: string;
}

export interface RoutineCard {
  path: string;
  title: string;
  schedule: string | null;
  on_demand: boolean;
  locked: string | null;
  current: DueInfo | null;
  next: DueInfo | null;
  in_progress: string | null;
  /** Audio scripts referenced by the routine (body + actions). */
  audio: string[];
}

/** A goal template's Today card (goal-aware TaskCard variant). */
export interface GoalCard {
  /** Resolved template path (`tasks/<name>.js`) — the goal-day key. */
  path: string;
  title: string;
  gtype: "min" | "max";
  /** `count` goals tick one per log; `minutes` goals log an amount. */
  unit: "count" | "minutes";
  target: number;
  today_count: number;
  status: string;
  /** Whether the template carries a session body (Start button). */
  has_body: boolean;
  /** Audio scripts referenced by the template (body + actions). */
  audio: string[];
}

export interface TaskCard {
  iid: string;
  title: string;
  template: string;
  deadline: string | null;
  status: string;
  /** Audio scripts referenced by the task's template. */
  audio: string[];
}

export interface StoreCard {
  path: string;
  title: string;
  description: string | null;
  price: number;
  stock: number | null;
  /** Audio scripts referenced by the entry's action. */
  audio: string[];
}

/** One routine occurrence on the Today view's day timeline. */
export interface TimelineItem {
  container: string;
  title: string;
  occurrence: string;
  due: string;
  window_end: string;
  status: "pending" | "in_progress" | "completed" | "failed" | "lapsed" | "lapsed-exempt";
  /** Ad-hoc on-demand start (activity history, not a timetable slot). */
  adhoc: boolean;
}

export interface V2Summary {
  balance: number;
  exemptions: { scope: string; ts: string; until: string }[];
  pending: { id: number; ts: string; kind: string; payload: string }[];
  ledger: { ts: string; delta: number; reason: string; source: string }[];
  routines: RoutineCard[];
  goals: GoalCard[];
  tasks: TaskCard[];
  store: StoreCard[];
  /** Routine occurrences overlapping today (local day). */
  timeline: TimelineItem[];
}

export interface ReconcileReport {
  materialized: number;
  lapsed: number;
  goal_days_evaluated: number;
  tasks_failed: number;
  actions_fired: number;
  lines: string[];
}

// ── Goal detail (v2_goal_history) ──────────────────────────────────────────

export interface GoalDay {
  day: string;
  count: number;
  status: string;
}

export interface GoalDetail {
  title: string;
  goal: Goal;
  success: Action[];
  failure: Action[];
  /** Recorded days, newest first. */
  history: GoalDay[];
}

// ── Prerender (v2_prerender) ───────────────────────────────────────────────

/** Summary of the visual clip prefetch phase of a prerender pass. */
export interface VisualPrefetchReport {
  /** Distinct `<visual>` configs found in the pass's scripts. */
  configs: number;
  /** Configs (re)resolved this pass (search + media downloads). */
  prefetched: number;
  /** Configs whose resolution failed. */
  failed: number;
  /** Per-config failure messages. */
  errors: string[];
}

export interface PrerenderReport {
  referenced: number;
  rendered: string[];
  fresh: number;
  gc_removed: string[];
  model_missing: boolean;
  errors: string[];
  /** Visual clip prefetch for the `<visual>` tags these scripts use. */
  visuals: VisualPrefetchReport;
}

// ── Invoke wrappers ────────────────────────────────────────────────────────

export function startRun(
  kind: "routine" | "task",
  ref: string,
  occurrence?: string,
): Promise<RunStart> {
  return invoke("v2_start_run", { kind, refId: ref, occurrence: occurrence ?? null });
}

/** A task template resolved for the chat's task embeds (see ChatEmbeds). */
export interface TaskInstanceRef {
  /** Null when no instance is open and `assign` was false. */
  iid: string | null;
  title: string;
}

/**
 * Resolve a task template (`tasks/name.js`, `name.js`, or bare `name`) to an
 * open task instance — assigning a fresh one first when `assign` is set and
 * none is open. Read-only with `assign: false` (title lookup only).
 */
export function resolveTaskInstance(
  template: string,
  assign: boolean,
): Promise<TaskInstanceRef> {
  return invoke("v2_resolve_task_instance", { template, assign });
}

export function finishRun(runId: string): Promise<RunOutcome> {
  return invoke("v2_finish_run", { runId });
}

export function failRun(runId: string): Promise<RunOutcome> {
  return invoke("v2_fail_run", { runId });
}

/** Log a goal template's progress: one tick for count goals, `minutes`
 * of time for minutes goals (required there, rejected for count goals).
 * This is the zero-friction surface — no instance, no session. */
export function goalLog(template: string, minutes?: number): Promise<GoalLogResult> {
  return invoke("v2_goal_log", { template, minutes: minutes ?? null });
}

export function purchase(entry: string): Promise<RunOutcome> {
  return invoke("v2_purchase", { entry });
}

export function fetchSummary(): Promise<V2Summary> {
  return invoke("v2_summary");
}

export function reconcile(): Promise<ReconcileReport> {
  return invoke("reconcile_schedule");
}

export function dismissPending(id: number): Promise<void> {
  return invoke("economy_dismiss_pending", { id });
}

/** Goal detail: the parsed goal block, action lists, and per-day history
 * (drives the goal inspector). */
export function fetchGoalDetail(template: string): Promise<GoalDetail> {
  return invoke("v2_goal_history", { template });
}

/**
 * Run a prerender pass. Without `paths`, EVERY script in the agent sandbox
 * is (re)rendered (container-referenced ones first, then everything else)
 * and renders of deleted scripts are GC'd; with `paths`, only the scripts
 * referenced by those container files (per-item prerender, without starting
 * anything).
 */
export function prerender(paths?: string[]): Promise<PrerenderReport> {
  return invoke("v2_prerender", { paths: paths ?? null });
}

// ── Screens (screens/*.js — stay-mounted run contexts) ────────────────────

/** One row of the Today Screens listing (`list_screens`). */
export interface ScreenCard {
  path: string;
  title: string | null;
  /** Parse error — Today shows it and refuses to open the screen. */
  error: string | null;
}

/** `open_screen`'s result: the run context started attached; the view
 * tears it down on navigation (`tm_teardown_run`). */
export interface ScreenStart {
  run_id: string;
  title: string;
  kind: "screen";
}

/** List `screens/*.js` (parse for titles/diags) for the Today section. */
export function listScreens(): Promise<ScreenCard[]> {
  return invoke("list_screens");
}

/** Open a screen: starts its stay-mounted run context (always attached
 * — screens are a UI concept) and returns the run id to render. */
export function openScreen(path: string): Promise<ScreenStart> {
  return invoke("open_screen", { path });
}

// ── Debug tooling (debug builds only; release stubs refuse) ───────────────

export interface DebugTimeState {
  enabled: boolean;
  offset_secs: number;
  /** The engine's current time, RFC3339 (UTC). */
  engine_now: string;
}

/** Whether debug tooling (time machine, point grants) is available. */
export function debugToolsEnabled(): Promise<boolean> {
  return invoke("debug_tools_enabled");
}

export function debugTimeState(): Promise<DebugTimeState> {
  return invoke("debug_time_state");
}

/**
 * Set the engine-clock offset (seconds). The caller must run `reconcile`
 * afterwards for the skip to materialize/lapse — exactly what the app does
 * on every view open and notifier tick anyway.
 */
export function debugSetTimeOffset(offsetSecs: number): Promise<DebugTimeState> {
  return invoke("debug_set_time_offset", { offsetSecs });
}

export function debugGrantPoints(delta: number): Promise<{ balance: number }> {
  return invoke("debug_grant_points", { delta });
}

// ── Display helpers ────────────────────────────────────────────────────────

/** Mirror of the backend's `template_to_path` (bare name → tasks/<n>.js). */
export function templateToPath(template: string): string {
  return template.endsWith(".js") ? template : `tasks/${template}.js`;
}

export function humanDuration(secs: number): string {
  if (secs % 86400 === 0) return `${secs / 86400}d`;
  if (secs >= 3600) return `${Math.floor(secs / 3600)}h ${Math.floor((secs % 3600) / 60)}m`;
  if (secs >= 60) return `${Math.floor(secs / 60)}m`;
  return `${secs}s`;
}

/** One-line human-readable summary of an action (detail views). */
export function describeAction(a: Action): string {
  switch (a.type) {
    case "points":
      return `${a.delta >= 0 ? "+" : ""}${a.delta} points`;
    case "task":
      return `assigns task “${a.template}”`;
    case "script":
      return `plays ${a.src}`;
    case "js":
      return `runs program ${a.src}`;
    case "notification":
      return `notifies: ${a.text}`;
    case "exemption":
      return `exemption (${a.scope}) for ${humanDuration(a.duration_secs)}`;
    case "agent":
      return `wakes the agent: ${a.message}`;
    case "roulette":
      return `roulette: ${a.outcomes
        .map((o) => `${describeAction(o.action)} (${o.weight || "off"})`)
        .join(" / ")}`;
  }
}

// ── Session launcher contract (App-level state → ScriptSessionView) ───────

export interface SessionRequest {
  kind: "routine" | "task";
  ref: string;
  occurrence?: string;
}
