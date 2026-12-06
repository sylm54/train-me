// ============================================================================
// tm.d.ts — the typed contract of the `tm:` modules
// ============================================================================
//
// Feature bodies are ES MODULES (top-level `await` is real) running inside
// the app's script runtime, one OS thread per run context. This file is the
// complete import surface a body may use:
//
//     import { show, wait, fail } from "tm:ui";
//     import { play } from "tm:audio";
//     import { readText, writeText } from "tm:fs";
//     import { open } from "tm:db";
//     import { vars, runId, points, occurrences, chastity, today, items } from "tm:data";
//     import { wake, decide } from "tm:agent";
//     import { framework, parts, load, writePrompt } from "tm:setup"; // onboarding script only
//
// There is NO ambient `tm` object — everything is an import.
//
// The run kinds: a routine/task/program/screen body, and the framework's
// ONBOARDING SCRIPT (`onboarding.js` at the sandbox root — shipped as
// `base/agent_files/onboarding.js`, started right after the framework's
// base is installed and again from Settings). Same grammar as a screen
// (front matter is `title` only), every module above, and `tm:setup`
// besides — which no other run may import.
//
// Body files may be `.js` or `.ts`. A `.ts` body is TypeScript: it is
// TYPECHECKED (strict) against this file in the validate_files pass and the
// type annotations are stripped (and only stripped — erasable syntax only:
// no enums, namespaces, or class parameter properties; they are validator
// errors) before boa executes it. Import styles: `import type { WidgetProps }
// from "tm:ui"` names the types below; a type used only in type positions
// is dropped from the emitted output automatically.
//
// Execution contract (read this once, it applies everywhere below):
//   - Bodies are strict-mode code (modules always are): implicit globals
//     throw `ReferenceError`; `with`, octal literals, and duplicate
//     parameter names are parse errors.
//   - Files under the sandbox root import each other normally
//     (`import { x } from "./lib/util.js"` — the `.js` extension is
//     optional; `./util.ts` imports a TypeScript sibling, which the runtime
//     strips the same way). Every import re-evaluates per run; module
//     top-level state never leaks across runs.
//   - Errors surface with file-absolute line numbers, exactly the lines
//     your editor shows.
//   - `fail(reason)` throws synchronously; catching it does not unspeak
//     the failure — the first reason wins even if the body resolves
//     normally afterwards.
//   - Headless runs (no webview — the Android cold path) degrade the UI
//     surface deterministically: `show` resolves to a stub handle for an
//     already-gone widget (`w.done`/`w.once` resolve `null` immediately),
//     `hide` no-ops, `notify` still logs, audio plays on a silent nominal
//     clock (prerendered manifests only — a stale manifest fails with a
//     clear message). Branch on `attached` instead of guessing.
//
// Timing truth is Rust-side and honors the debug time machine in debug
// builds: `wait`, audio end/marks, and engine day-rolling all move
// together when time is skipped.

// ── tm:ui — stage, timing, the user-visible stream ──────────────────────────

declare module "tm:ui" {
  /**
   * Resolve after `seconds` (fractions fine). Rust owns the clock; a
   * debug time-machine skip fast-forwards pending waits.
   */
  export function wait(seconds: number): Promise<null>;

  /**
   * Show a widget on the stage (appends a block to the vertical flow, in
   * creation order). Rejects on invalid props (the error names the prop).
   * `id` is the widget's address — `hide(id)` or `w.remove()` takes it
   * down. Overlay composition (e.g. a full-bleed background behind
   * content) is the `stack` widget. Headless: resolves to a stub handle
   * (see below).
   */
  export function show(id: string, props: WidgetProps): Promise<WidgetHandle>;

  /** Take a widget (by id or handle) off the stage. Idempotent. */
  export function hide(target: string | WidgetHandle): Promise<null>;

  /**
   * A user-visible toast (OS notification when the app is backgrounded).
   * Also lands in the activity log.
   */
  export function notify(text: string): Promise<null>;

  /**
   * Fail the run NOW. Throws synchronously; the first reason wins even if
   * the body catches the throw and resolves anyway. Typed `never`: the
   * line after `fail()` does not meaningfully execute.
   */
  export function fail(reason: string): never;

  /**
   * Append to the activity stream (`activity.db`, feature/action/details)
   * — the agent and the Today history read this. `details` stringifies.
   */
  export function log(feature: string, action: string, details?: unknown): Promise<null>;

  /**
   * `true` when a webview renders this run. Headless bodies should check
   * it before promising interactivity or fresh audio renders.
   */
  export const attached: boolean;

  // ── Widget handles ────────────────────────────────────────────────────────

  /**
   * `show`'s result. Events/state flow through the webview: the widget
   * component reports state snapshots (`w.state`), events (`w.on`/`w.once`),
   * and completion (`w.done`) back into the runtime.
   */
  interface WidgetHandle {
    /** The stage id this handle addresses. */
    id: string;
    /**
     * Resolves with the widget's completion value (`buttons` → the picked
     * item, `slider` → the final value, `input` → the submitted text, …).
     * `null` once the widget is REMOVED (gone is an answer, not a hang).
     * Widgets that never complete (e.g. `text`) resolve only via removal.
     */
    readonly done: Promise<unknown>;
    /** Latest state snapshot the widget reported (sync getter). */
    readonly state: Record<string, unknown> | null;
    /** Merge a patch into the widget's props (re-validated; may reject). */
    set(patch: Partial<WidgetProps>): Promise<null>;
    /**
     * Subscribe to a widget event (e.g. `"pick"`, `"change"`, `"submit"`,
     * `"tick"`, `"done"` — per widget type). Returns an unsubscribe fn.
     */
    on(event: string, cb: (payload: unknown) => void): () => void;
    /** Next event as a promise. `null` when the widget is removed first. */
    once(event: string): Promise<unknown>;
    /** Remove the widget (same as `hide(w)`). */
    remove(): Promise<null>;
    /**
     * Ask the mounted `voice` widget to record + save a take; resolves
     * with the sandbox-relative file path. Headless: rejects.
     */
    save(name: string): Promise<string>;
  }

  // ── Widget props (validated Rust-side — typos reject the `show`) ─────────
  //
  // Each interface below is the exact prop surface the validator reads —
  // props not listed are DROPPED silently (not errors), so a prop that is
  // missing here does nothing. `w.done` results and events are noted per
  // type. The stage is a vertical flow: `show` appends a full-width,
  // content-height block; overlay composition is `stack`.

  /** Any registered widget's props. `type` selects the shape. */
  type WidgetProps =
    | TextProps
    | ChecklistProps
    | ButtonsProps
    | SliderProps
    | InputProps
    | TierlistProps
    | TimerProps
    | MediaProps
    | BeatmeterProps
    | VoiceProps
    | LockProps
    | StackProps
    | ProgressProps
    | StatProps
    | ChartProps
    | MultiselectProps
    | RatingProps
    | RankingProps
    | TierGridProps
    | BoolGridProps
    | ItemsProps;

  /**
   * The keys every QUESTION widget shares (`buttons`, `input`, `tierlist`,
   * `multiselect`, `rating`, `ranking`, `tiergrid`, `boolgrid`, `items`):
   *
   *  - `prompt` — the question, above the answer.
   *  - `hint` — a line under the prompt.
   *  - `skip` — the label of a Skip button. Pressing it completes the
   *    widget with `null`, so `await w.done` tells "skipped" from an
   *    answer (`w.done` resolving `null` otherwise means "removed").
   *  - `note` — the placeholder of a notes box under the answer. With it
   *    the done value is `{ answer, note }` instead of the bare answer,
   *    and a widget that completes on its own (`buttons`, `tierlist`,
   *    `rating`) grows a Continue button instead.
   */
  interface QuestionProps {
    prompt?: string;
    hint?: string;
    skip?: string;
    note?: string;
  }

  interface TextProps {
    type: "text";
    /** Markdown body. */
    text: string;
    /** Optional heading rendered above the body. */
    title?: string;
    // done: `true` as soon as it is shown (it "completes" on mount);
    // removal resolves `null`. No events.
  }

  interface ChecklistProps {
    type: "checklist";
    /** Non-empty item labels; completion = all checked. */
    items: string[];
    title?: string;
    // done: the checked labels (`string[]`) once everything is checked;
    // event `change` — checked labels so far.
  }

  interface ButtonsProps extends QuestionProps {
    type: "buttons";
    /** The choices; `w.done` resolves with the picked label. */
    items: string[];
    // done: the picked label (or `{ answer, note }` with a `note` box);
    // event `pick` — the label.
  }

  interface SliderProps {
    type: "slider";
    min: number;
    max: number;
    /** Positive; default 1. */
    step?: number;
    /** Snapped into the range; default: midpoint. State: `value`. */
    initial?: number;
    label?: string;
    // done: never — reports via `change` until removed (`null`);
    // event `change` — the current value.
  }

  interface InputProps extends QuestionProps {
    type: "input";
    /** Submit button text (required). */
    submit: string;
    label?: string;
    placeholder?: string;
    /** Multi-line textarea instead of a one-line field. */
    multiline?: boolean;
    // done: the submitted string (or `{ answer, note }` with a `note`
    // box); event `change` — the draft text. State `{ text }`.
  }

  interface TierlistProps extends QuestionProps {
    type: "tierlist";
    /** ≥ 2 unique tier names (top → bottom). */
    tiers: string[];
    /** ≥ 2 unique items the user drags into tiers. */
    items: string[];
    // done: the placement — `{ [tier]: string[] }` (non-empty tiers) once
    // every item is in a tier (or `{ answer, note }` with a `note` box);
    // event `change` — the placement so far. State `{ placement }`.
  }

  interface MultiselectProps extends QuestionProps {
    type: "multiselect";
    /** The options (≥ 1 unique labels). */
    items: string[];
    /** How many picks Continue requires; default 0. */
    min?: number;
    /** How many picks are allowed; default: every item. */
    max?: number;
    /** Preselected items (a subset of `items`, within `min`/`max`). */
    initial?: string[];
    /** Default `"Continue"`. */
    submit?: string;
    // done: the picked labels in `items` order (≥ min, ≤ max), `null` on
    // Skip, `{ answer, note }` with a `note` box; event `change` — the
    // picked labels. State `{ picked }`.
  }

  interface RatingProps extends QuestionProps {
    type: "rating";
    /** The scale's lower end — whole number, default 1. */
    min?: number;
    /** The upper end — default 10. At most 50 steps above `min`. */
    max?: number;
    /** Words under the ends of the scale. */
    minLabel?: string;
    maxLabel?: string;
    /** Preselected value (between `min` and `max`). */
    initial?: number;
    // done: the chosen number — on the pick itself, or on Continue with a
    // `note` box (`{ answer, note }`); `null` on Skip; event `change` —
    // the value. State `{ value }` (null until picked).
  }

  interface RankingProps extends QuestionProps {
    type: "ranking";
    /** ≥ 2 unique items to put in order. */
    items: string[];
    /** The opening order — the items as given, or a permutation of them. */
    initial?: string[];
    /** Default `"Continue"`. */
    submit?: string;
    // done: the items in order, best first (or `{ answer, note }` with a
    // `note` box); event `change` — the order. State `{ order }`.
  }

  interface TierGridProps extends QuestionProps {
    type: "tiergrid";
    /** ≥ 2 unique row tiers. */
    rows: string[];
    /** ≥ 2 unique column tiers. */
    cols: string[];
    /** ≥ 1 unique item; each goes into exactly one cell. */
    items: string[];
    /** What the rows / columns mean (axis captions). */
    rowLabel?: string;
    colLabel?: string;
    // done: the placement — `{ [row]: { [col]: string[] } }` (non-empty
    // cells and rows only) once every item is placed (or
    // `{ answer, note }` with a `note` box); event `change` — the
    // placement so far. State `{ placement }`.
  }

  interface BoolGridProps extends QuestionProps {
    type: "boolgrid";
    /** ≥ 1 row labels. */
    rows: string[];
    /** ≥ 1 column labels. */
    cols: string[];
    rowLabel?: string;
    colLabel?: string;
    /** The boxes that open ticked: `{ [row]: [column labels] }`. */
    initial?: Record<string, string[]>;
    /** Default `"Continue"`. */
    submit?: string;
    // done: `{ [row]: [ticked columns] }` (non-empty rows only, columns in
    // `cols` order), `null` on Skip, `{ answer, note }` with a `note`
    // box; event `change` — the same map. State `{ checked }`.
  }

  /**
   * The inventory editor: the user lists what they own, each item typed
   * by the framework's `item_types.json`. The widget opens on the whole
   * inventory (stored items, editable) plus the `initial` drafts; the
   * user adds, edits and removes, then saves.
   */
  interface ItemsProps extends QuestionProps {
    type: "items";
    /** Items the script hands over, prefilled as UNSAVED drafts (a
     * backup it just read with `importFile`, a suggestion to confirm). */
    initial?: {
      /** Required — non-empty. */
      name: string;
      description?: string;
      /** An item type id; absent = `other`. */
      type?: string;
      tags?: string[];
      meta?: Record<string, import("tm:data").MetaValue>;
    }[];
    /** Default true — Save needs no item. `false` requires at least one. */
    allowEmpty?: boolean;
    /** Limit the type picker to these item type ids. */
    types?: string[];
    /** Accepted as another spelling of `prompt`. */
    title?: string;
    /** Default `"Save"`. */
    submit?: string;
    // done: the inventory as it stands after saving —
    // `import("tm:data").Item[]` — or `null` on Skip (nothing written).
    // Every edit emits `change` and mirrors `{ items, count }` into
    // `w.state`.
  }

  interface TimerProps {
    type: "timer";
    /** Seconds; positive. */
    duration: number;
    /** `"down"` counts to zero, `"up"` counts from zero. */
    mode: "down" | "up";
    label?: string;
    // done: `true` when a `"down"` timer hits 0; `"up"` never completes;
    // event `tick` — seconds remaining ("down") / elapsed ("up").
  }

  interface MediaProps {
    type: "media";
    /** Local sandbox-relative files (exclusive with `url`). */
    file?: string | string[];
    /** Remote URLs (exclusive with `file`). */
    url?: string | string[];
    /** Live source when neither `file` nor `url` (default `"redgifs"`). */
    source?: string;
    /** Comma string or array; live-source niche filter. */
    niche?: string | string[];
    /** Comma string or array; free-form tag filter for live sources. */
    tags?: string | string[];
    /** Comma string or array; tags to EXCLUDE from live sources. */
    block?: string | string[];
    /** Free-text search query for live sources. */
    query?: string;
    /** Live-source ordering: top | top7 | top28 | latest | score | trending. */
    order?: string;
    /** Switch slides every N seconds or a `"min..max"` range (default `"5..9"`). */
    every?: number | string;
    /** Tempo alternative to `every` (exclusive): fixed 60/bpm seconds. */
    bpm?: number;
    /** Slides per playlist, 1–40 (default 16). */
    count?: number;
    /** `"off"` (default) or `"meta"` — show each live slide's own caption. */
    captions?: "off" | "meta";
    /**
     * Comma string or array of per-slide effects: cut | zoom | pulse | shake |
     * flash | grayscale | sepia | contrast | blur | vignette | scanlines.
     */
    effect?: string | string[];
    /** Authored caption lines — shuffled, one per slide (beat `captions`). */
    lines?: string | string[];
    /**
     * Block height (px) for direct flow use; absent, the widget fills its
     * frame (in a stack `fill` slot that is the whole slot).
     */
    h?: number;
    // done: never — plays until removed (`null`); event `tick` — the new
    // slide index on every switch.
  }

  interface BeatmeterProps {
    type: "beatmeter";
    /** Positive. */
    bpm: number;
    /** `X` accent / `x` normal / `.` rest; default `"x"`. */
    pattern?: string;
    /** Sandbox-relative sound file to beat with (absent = silent meter). */
    sound?: string;
    /** 0..1.5; default 0.5. */
    volume?: number;
    /** Accent multiplier ≥ 0; default 1.5. */
    accentGain?: number;
    /** Sync beats to a playing audio handle (pass the handle itself). */
    sync?: import("tm:audio").AudioHandle;
    // done: never — runs until removed (`null`); event `beat` —
    // `{ index, accent }` on every clicked beat.
  }

  interface VoiceProps {
    type: "voice";
    /** Subset of: pitch, resonance, intonation, weight, loudness, genderspace. */
    analyzers?: string[] | string;
    minHz?: number;
    maxHz?: number;
    targetHz?: number;
    targetCentroid?: number;
    targetDb?: number;
    /** Seconds (number) or `"90s"`/`"5m"`/`"1h"`/`"2d"`; default 60. */
    duration?: number | string;
    /** 0..1; default 0.75 — the score the take must hold to complete. */
    requiredScore?: number;
    /** 0..1; default 0 — fraction of the window the score must hold. */
    holdRatio?: number;
    // done: `{ score, passed, metrics, lines }` when the take ends (or
    // `null` on removal); event `tick` — per second:
    // `{ elapsed, remaining, score, held }`. `w.state.recording` mirrors
    // the REC dot; `w.save(name)` writes the captured take.
  }

  interface LockProps {
    type: "lock";
    state: "locked" | "unlocked";
    // done: the reached state string (immediately when already in it);
    // no events. See docs/internal/chastity.md.
  }

  /**
   * Overlay composition: the stage is a vertical flow, and `stack` is the
   * one widget that overlays — absolutely-positioned children inside its
   * box, in child order (later = on top). Stack height is max(`minH`, the
   * tallest non-fill child); a stack of only `fill` children needs `minH`.
   * Stacks nest arbitrarily.
   *
   * VISUAL COMPOSITION ONLY: children get no script surface (no `w.done`,
   * no events, no state) and a child `id` is a React key, not a stage
   * address. Talk to widgets by showing them at the top level.
   */
  interface StackProps {
    type: "stack";
    /** Child specs, in z order. */
    children: {
      /**
       * A string anchor — `"fill"` stretches the child to the stack's box,
       * the others anchor it to an edge/corner — or an `{ align, inset,
       * pad }` object (align both axes, default center; inset = px padding
       * from the stack edge; pad = px sizing shrink inside the place).
       * Default `"center"`.
       */
      place?:
        | "fill" | "center" | "top" | "bottom" | "left" | "right"
        | "topLeft" | "topRight" | "bottomLeft" | "bottomRight"
        | {
            align?: "start" | "center" | "end";
            inset?: number | { t?: number; r?: number; b?: number; l?: number };
            pad?: number | { t?: number; r?: number; b?: number; l?: number };
          };
      /** The child widget's props (same per-type shapes as `show`). */
      widget: { type: string; id?: string } & Record<string, unknown>;
    }[];
    /** px lower bound for the stack's height; default 0. */
    minH?: number;
    /** Default edge spacing (px) for string anchors; default 0. */
    gap?: number;
  }

  /** A determinate bar. No done (until removed → `null`); no events. */
  interface ProgressProps {
    type: "progress";
    /** 0..1. */
    value: number;
    label?: string;
    /** Default `"info"`. */
    tone?: "info" | "warn" | "danger" | "success";
    /** Animated stripes. Default false. */
    striped?: boolean;
    // done: never — removal resolves `null`; no events. State `{ value }`:
    // `w.set({ value: 0.5 })` moves the bar.
  }

  /** A label/value table card. Completes on mount like `text` (`true`). */
  interface StatProps {
    type: "stat";
    rows: { label: string; value: string | number; hint?: string }[];
    title?: string;
  }

  /** A tiny inline chart. No done (until removed → `null`); no events. */
  interface ChartProps {
    type: "chart";
    kind: "sparkline" | "bars";
    /** Non-empty array of finite numbers. */
    data: number[];
    /** Scale bounds; default: the data's own range. */
    min?: number;
    max?: number;
    label?: string;
    /** Default `"info"`. */
    tone?: "info" | "warn" | "danger" | "success";
    // done: never — removal resolves `null`; no events. State `{ data }`:
    // `w.set({ data: [...] })` re-renders.
  }
}

// ── tm:audio — prerendered TTS scripts ──────────────────────────────────────

declare module "tm:audio" {
  /**
   * Run the manifest pipeline for a `.xml` TTS script (renders only when
   * stale; the same progress pill the manual prerender shows). Does not
   * play.
   */
  export function prepare(src: string): Promise<null>;

  /**
   * Prepare AND start playback; resolves when playback actually starts
   * (attached) or on the nominal clock immediately (headless). Attached
   * runs with no mounted audio surface fall back to the nominal clock
   * too — a handle that started nominal stays nominal for its lifetime.
   */
  export function play(src: string): Promise<AudioHandle>;

  /**
   * A playing TTS script. The webview walks the rendered manifest; Rust
   * owns the timing truth (positions are nominal seconds).
   */
  interface AudioHandle {
    /** Resolves `null` on natural end / `stop()`; rejects with the reason on error. */
    readonly end: Promise<null>;
    /** Nominal position (seconds). Sync getter. */
    readonly position: number;
    /** Total nominal duration (`Infinity` for unbounded scripts). */
    readonly duration: number;
    readonly playing: boolean;
    pause(): Promise<null>;
    resume(): Promise<null>;
    /** Settles `end` like a natural end. */
    stop(): Promise<null>;
    /** 0..1. */
    setVolume(v: number): Promise<null>;
    /** 0.5..1.5. */
    setSpeed(rate: number): Promise<null>;
    /** Resolve when the script crosses `<mark name>`/`<zone name>`; `null` if playback ends first. */
    mark(name: string): Promise<null>;
    zone(name: string): Promise<null>;
    /** Nominal seconds until the boundary (≥ 0). */
    timeUntil(name: string): Promise<number>;
    /** Restart the walk at a zone/mark; everything before it is dropped. */
    seek(name: string): Promise<null>;
    /**
     * Restart at a zone and play it `n` times in total (omit `n` = loop
     * until `stop()`/`seek`), then continue with whatever follows.
     */
    loopZone(name: string, n?: number): Promise<null>;
  }
}

// ── tm:fs — general files under the agent sandbox root ──────────────────────

/**
 * Sandbox files. Every path is jailed under `agent_data/` — `../`
 * escapes are rejected op errors, not silent reads. Reads are open to
 * everything; MUTATIONS refuse the app-managed paths: `activity.db`
 * (and its journal sidecars) and everything under `docs/internal/`.
 * Writes create missing parent directories (like the bash `write` tool).
 */
declare module "tm:fs" {
  export function readText(path: string): Promise<string>;
  export function writeText(path: string, contents: string): Promise<null>;
  export function appendText(path: string, contents: string): Promise<null>;
  /**
   * Raw bytes as a real `Uint8Array` (they never travel through JSON).
   * Note: raw byte writes to a DB file bypass journaling — never mix
   * engines on one file (see docs/internal/data.md).
   */
  export function readBytes(path: string): Promise<Uint8Array>;
  export function writeBytes(path: string, bytes: Uint8Array): Promise<null>;
  /** Directory listing; omit `path` for the sandbox root. */
  export function list(path?: string): Promise<FileEntry[]>;
  export function mkdir(path: string): Promise<null>;
  /** Recursive for directories; errors when the target is missing. */
  export function remove(path: string): Promise<null>;
  export function move(from: string, to: string): Promise<null>;
  /** Recursive for directories. Only the destination is carve-out checked. */
  export function copy(from: string, to: string): Promise<null>;
  export function exists(path: string): Promise<boolean>;

  /**
   * Hand a file OUT to the user through the app's dialogs — the same
   * exchange the Inventory tab's Export / Import use. Needs the app UI
   * (rejects headless). Desktop: a save dialog prefilled with `name` —
   * cancelling REJECTS with "export cancelled" (never a silent no-op).
   * Android: written to `Downloads/train-me/<name>` and offered through
   * the share sheet; resolves with a warning note, or `null`.
   */
  export function exportFile(
    name: string,
    contents: string | Uint8Array,
    opts?: { mime?: string },
  ): Promise<string | null>;

  /**
   * Ask the user to pick a file and read it. `opts.filters` shapes the
   * dialog's type filter. Resolves `null` when the user cancels — not an
   * error. `text` is the file as UTF-8, or `null` when it is not valid
   * UTF-8 (`bytes` always has it).
   */
  export function importFile(opts?: {
    filters?: { name: string; extensions: string[] }[];
  }): Promise<{ name: string; bytes: Uint8Array; text: string | null } | null>;

  interface FileEntry {
    /** Sandbox-relative path. */
    path: string;
    kind: "file" | "dir";
    /** File size in bytes (0 for dirs). */
    bytes: number;
    /** RFC 3339 mtime, or null when unavailable. */
    modified: string | null;
  }
}

// ── tm:db — SQLite on your own files ────────────────────────────────────────

/**
 * SQLite, one ENGINE per file (docs/internal/data.md): connections pin
 * `journal_mode = DELETE` so the bash `sqlite` builtin (Turso, whole-file
 * snapshots) and this module agree on the on-disk image. Never open the
 * same file with two engines at once; share one `Database` handle within
 * a run instead. `activity.db` opens readonly-only; `docs/internal/**`
 * refuses every open. The connection dies with the RUN even if you never
 * call `close()`.
 */
declare module "tm:db" {
  export function open(path: string, opts?: { readonly?: boolean }): Promise<Database>;

  interface Database {
    /** Rows as objects (column name → value). Blobs come back as byte arrays. */
    query(sql: string, params?: unknown[]): Promise<Record<string, unknown>[]>;
    /** `INSERT`/`UPDATE`/`DELETE`/DDL. */
    exec(sql: string, params?: unknown[]): Promise<{ changes: number }>;
    close(): Promise<null>;
  }
}

// ── tm:data — engine-curated reads (the engine DB schema stays private) ─────

declare module "tm:data" {
  /**
   * Frozen run-context snapshot (same values the engine computed at
   * start: `weekday`, `hour`, `points`, `streak`, `done`, … — target-
   * specific stats only on routine/task runs).
   */
  export const vars: Record<string, string | number | boolean>;

  /**
   * THIS run's id. The only idempotency tooling you get: namespace your
   * outputs with it (e.g. write to `out/${runId}.json`).
   */
  export const runId: string;

  /**
   * Points ledger, grouped per local day (default last 30 days, oldest
   * first). `series[].balance` is the balance at that day's END;
   * `balance` is the current balance.
   */
  export function points(days?: number): Promise<{
    balance: number;
    series: { day: string; delta: number; balance: number }[];
  }>;

  /**
   * One routine's occurrence history, newest first (`{ day, status }`,
   * day = local day of resolution). Statuses: `completed`, `failed`,
   * `lapsed`, `lapsed-exempt`, `in_progress`, `pending`. Default limit 90.
   */
  export function occurrences(
    container: string,
    opts?: { limit?: number },
  ): Promise<{ day: string; status: string }[]>;

  /**
   * One goal template's per-day progress, newest first (default last 30
   * days). `count` is the day's total in the goal's unit (occurrences or
   * minutes); `status` is `open`, `success`, `failed`, or `exempt`
   * (streak-neutral). Rejects when the template has no `goal:`.
   */
  export function goalProgress(
    template: string,
    opts?: { days?: number },
  ): Promise<
    { day: string; count: number; target: number; unit: "count" | "minutes"; status: string }[]
  >;

  /**
   * Lock state only — the hidden code never crosses to bodies.
   */
  export function chastity(): Promise<{ locked: boolean; lockedAt: string | null }>;

  /**
   * The engine's Today view, curated: the local day, the balance, today's
   * routine timeline, the goal day-cards, and the open task instances.
   * `timeline[]`: `{ container, title, occurrence, due, window_end,
   * status, adhoc }`. `goals[]`: `{ path, title, gtype, unit, target,
   * today_count, status, has_body, audio }` (goal templates — tasks with
   * a `goal:` block; `has_body` marks the ones whose completion marks
   * progress). `tasks[]`: `{ iid, title, template, deadline, status,
   * audio }`.
   */
  export function today(): Promise<{
    day: string;
    balance: number;
    timeline: Record<string, unknown>[];
    goals: Record<string, unknown>[];
    tasks: Record<string, unknown>[];
  }>;

  /**
   * The user's inventory — every stored item, by id. Read-only here: an
   * item is added or changed through the `items` widget (the user
   * confirms every edit) or the Inventory tab.
   */
  export function items(): Promise<Item[]>;

  /**
   * The item types the framework declares in `item_types.json`
   * (sandbox root), inheritance applied — a child type lists its own
   * tags and fields plus its parent chain's. The implicit, free-form
   * `other` type is always present (last).
   */
  export function itemTypes(): Promise<ItemType[]>;

  type MetaValue = number | string | boolean;

  interface Item {
    id: number;
    name: string;
    description: string;
    /** An `ItemType` id; `other` for an untyped item. */
    type: string;
    /** The type's tags this item carries (free-form on `other`). */
    tags: string[];
    /** One value per metadata field of the type (free-form on `other`). */
    meta: Record<string, MetaValue>;
    /** RFC 3339. */
    created_at: string;
    updated_at: string;
  }

  interface ItemType {
    id: string;
    name: string;
    description: string;
    /** The parent type's id, when it has one. */
    parent?: string;
    /** The tags an item of this type can carry. */
    tags: string[];
    /** The metadata fields an item of this type fills in, in order. */
    metadata: {
      id: string;
      label: string;
      type: "number" | "string" | "bool";
      /** Display unit of a number (`cm`, `min`, …). */
      unit?: string;
      required?: boolean;
      min?: number;
      max?: number;
      default?: MetaValue;
    }[];
  }
}

// ── tm:agent — wake + decide ────────────────────────────────────────────────

declare module "tm:agent" {
  /**
   * Queue an agent turn (the same FIFO the `agent {message}` action
   * feeds — fire-and-forget, single-flight). Rejects when no agent
   * runtime exists (headless engine passes).
   */
  export function wake(message: string): Promise<null>;

  /**
   * A cheap constrained classifier over the configured model (the
   * `decide` settings slot, falling back to `main`). One completion,
   * temperature 0; any failure — including no API key — degrades to the
   * deterministic local fallback, always marked
   * `source: "local", confidence: 0` so you can distrust it.
   * Malformed REQUESTS reject the promise (that is a bug, not a fallback).
   */
  export function decide(req: DecisionRequest): Promise<Decision>;

  type DecisionRequest =
    | { kind: "classify"; labels: string[]; context: string }
    | { kind: "route"; options: string[]; context: string }
    | { kind: "yesno"; question: string; context: string }
    | { kind: "probability"; statement: string; context: string };

  type Decision = {
    kind: string;
    /** classify/route: the chosen label/option. */
    label?: string;
    /** yesno */
    yes?: boolean;
    /** probability: 0..1 */
    p?: number;
    /** 0..1 */
    confidence: number;
    /** `"local"` = deterministic fallback, not a model opinion. */
    source: "model" | "local";
  };
}

// ── tm:setup — the onboarding script's install access ───────────────────────

/**
 * Importable by the framework's ONBOARDING SCRIPT ONLY (`onboarding.js`):
 * in any other run the import is a load error saying so.
 *
 * Two halves. **Parts** — `parts()` lists what the framework package
 * ships beyond `base/`; `load(part, filter?)` merges one into the live
 * install (`prompts/` → the prompt store, `agent_files/` → the sandbox
 * root), the filter being a destination-relative glob
 * (`rules/*.md`, `prompts/main_agent.md`, `hypnos/**`) that narrows the
 * copy — so one part can be loaded slice by slice without splitting it
 * into many; `unload` takes a load back out; `loaded()` is the current
 * selection and opens on what an earlier setup left installed. The
 * manifest's `preserve` globs are honoured exactly as at install, and
 * every load/unload is recorded — a framework update re-applies the
 * loaded parts before this script runs again.
 *
 * **Prompt files** — the `*Prompt` functions address the prompt store
 * (the files the system prompt is composed from), jailed like `tm:fs`.
 * That is how answers reach the agent: the script writes them into a
 * prompt file the system prompt includes.
 */
declare module "tm:setup" {
  /** The installed framework's identity (from its manifest). */
  export const framework: {
    id: string;
    name: string;
    version: string;
    description: string;
  };

  /** Every part folder of the installed package, besides `base`. */
  export function parts(): Promise<string[]>;

  /** The parts currently loaded, in load order (`filter` null = whole). */
  export function loaded(): Promise<{ part: string; filter: string | null }[]>;

  /**
   * Merge a part into the live install and record it. Idempotent: a part
   * already loaded as asked is copied again. A whole-part load supersedes
   * the part's earlier filtered loads. Rejects for a part the package
   * does not ship (the error lists the available ones) or a bad filter.
   */
  export function load(
    part: string,
    filter?: string,
  ): Promise<{ prompts: number; agentFiles: number; preserved: number }>;

  /**
   * Take what `load` put down back out: with a `filter`, just that
   * slice; without, every load of the part. A file another provider still
   * ships (base, or a part loaded later) is restored from it; a file
   * nobody else provides is deleted; preserved files are never touched.
   * Rejects when nothing matching is loaded.
   */
  export function unload(
    part: string,
    filter?: string,
  ): Promise<{ prompts: number; agentFiles: number }>;

  /** Prompt-store listing (paths relative to the store root). */
  export function listPrompts(path?: string): Promise<import("tm:fs").FileEntry[]>;

  export function readPrompt(path: string): Promise<string>;

  /** Write (parents created). */
  export function writePrompt(path: string, contents: string): Promise<null>;

  /** Append to a prompt file (created when missing). */
  export function appendPrompt(path: string, contents: string): Promise<null>;

  /**
   * Replace `oldString` with `newString`. Default: `oldString` must occur
   * exactly once (an ambiguity rejects); `{ all: true }` replaces every
   * occurrence.
   */
  export function editPrompt(
    path: string,
    oldString: string,
    newString: string,
    opts?: { all?: boolean },
  ): Promise<{ path: string; replacements: number; bytes: number }>;

  /** Delete a prompt file (or a folder of them). Errors when missing. */
  export function removePrompt(path: string): Promise<null>;
}
