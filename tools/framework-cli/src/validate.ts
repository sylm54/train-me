/**
 * Format grammar validator — TypeScript port of the essential checks from
 * train-me's canonical Rust parsers (`src-tauri/src/format.rs`, spec:
 * FORMAT.md; the app-side report lives in `src-tauri/src/validators.rs`).
 * The app's `validate_files` remains authoritative; this port exists so
 * framework CI can catch the same classes of errors before packaging. Keep
 * in sync when the grammar changes.
 *
 * Feature files are script files (`.js`, or `.ts` TypeScript) with a
 * comment front-matter block — opens with `/*---`, closes with `---` + a
 * block-comment end — and a raw ES-module body. Containers:
 * `routines/`, `tasks/` (optionally goal templates via a `goal:` block),
 * `js/` (programs), `screens/`, the framework's onboarding script
 * (`base/agent_files/onboarding.js`), plus `store/*.json` and the item
 * types (`base/agent_files/item_types.json`). `.ts` bodies are
 * typechecked and type-stripped by the APP (embedded tsr compiler
 * against `docs/internal/tm.d.ts`) — this CLI only parses their grammar.
 */

export interface Diag {
  severity: "error" | "warning";
  message: string;
  line?: number;
}

// ── comment front-matter (mirrors split_js_frontmatter) ───────────────────

export type JsFrontmatter =
  | { kind: "missing" }
  | { kind: "unterminated" }
  | { kind: "block"; fm: string; body: string };

/**
 * Split a feature file into its comment front-matter block and its raw
 * body. The first line must be exactly `/*---` (a trailing `\r` from CRLF
 * files is tolerated) and the block ends with the first line that is
 * exactly the closer (`---` + block-comment end). The body is returned
 * verbatim.
 */
export function splitJsFrontmatter(content: string): JsFrontmatter {
  const firstNl = content.indexOf("\n");
  const first = firstNl === -1 ? content : content.slice(0, firstNl + 1);
  if (first.replace(/\r\n$/, "").replace(/\n$/, "") !== "/*---") {
    return { kind: "missing" };
  }
  let offset = first.length;
  const rest = content.slice(offset);
  let searchFrom = 0;
  for (;;) {
    const nl = rest.indexOf("\n", searchFrom);
    const line = nl === -1 ? rest.slice(searchFrom) : rest.slice(searchFrom, nl + 1);
    if (line.replace(/\r\n$/, "").replace(/\n$/, "") === "---*/") {
      const fm = content.slice(first.length, offset + searchFrom);
      const body = content.slice(offset + searchFrom + line.length);
      return { kind: "block", fm, body };
    }
    if (nl === -1) break;
    searchFrom = nl + 1;
  }
  return { kind: "unterminated" };
}

/** 1-based file line of the first body line (1 `/*---`, fm interior, closer, body). */
export function jsBodyFirstLine(fm: string): number {
  // Line count of the fm interior (Rust `str::lines()` semantics: a trailing
  // newline does not start another line; the empty string has zero lines).
  const n = fm === ""
    ? 0
    : fm.endsWith("\n") ? fm.split("\n").length - 1 : fm.split("\n").length;
  return n + 3;
}

/**
 * Every quoted string in a body that ends in `.xml` — single or double
 * quotes. Mirrors format.rs `script_srcs_in_body`: the body is arbitrary
 * JS and the scan deliberately over-approximates rather than parse it.
 */
export function scriptSrcsInBody(body: string): string[] {
  const out: string[] = [];
  for (const m of body.matchAll(/("[^"\r\n]*\.xml")|('[^'\r\n]*\.xml')/g)) {
    out.push((m[1] ?? m[2])!.slice(1, -1));
  }
  return out;
}

/**
 * Syntax-check a body in MODULE goal — bodies are evaluated as ES modules
 * by the runtime (top-level `await` and `import`/`export` are legal; a
 * top-level `return` is not), so the check parses module-goal too, via
 * Bun's transpiler. The output is discarded; parsing alone catches
 * syntax errors. The app's boa validator reports exact file lines; this
 * check is the coarse CI net (Bun's error carries no position).
 */
export function checkJsSyntax(body: string, _bodyFirstLine: number, diags: Diag[]): void {
  const transpiler = new Bun.Transpiler({ loader: "js" });
  try {
    transpiler.transformSync(body);
  } catch (e) {
    const msg = e instanceof Error ? e.message : String(e);
    diags.push({ severity: "error", message: `invalid JavaScript (module goal): ${msg}` });
  }
}

// ── kv blocks ──────────────────────────────────────────────────────────────

type FValue = string | number | boolean | FValue[] | { [k: string]: FValue };
type FMap = { [k: string]: FValue };

function parseScalar(t: string): FValue {
  if (t === "true") return true;
  if (t === "false") return false;
  if (/^-?\d+$/.test(t)) return parseInt(t, 10);
  const q = t.match(/^(['"])([\s\S]*)\1$/);
  return q ? q[2] : t;
}

/** Parse a kv block (front-matter) into a nested map — mirrors format.rs
 * `parse_kv_block`/`parse_kv_lines`: blank/`#` lines never open or continue
 * blocks; tabs error; `key:` with deeper lines opens a nested block (the
 * goal grammar); deeper lines after a valued key are errors. */
export function parseKv(
  text: string,
  firstLine: number,
  diags: Diag[],
): FMap {
  // Materialize the meaningful lines with their indentation.
  const lines: [number, number, string][] = [];
  for (const [i, raw] of text.split("\n").entries()) {
    const lineNo = firstLine + i;
    const content = raw.trim();
    if (!content || content.startsWith("#")) continue;
    const indent = raw.length - raw.trimStart().length;
    if (raw.slice(0, indent).includes("\t")) {
      diags.push({
        severity: "error",
        line: lineNo,
        message: "indent with spaces, not tabs (tabs would make block nesting ambiguous)",
      });
      continue;
    }
    lines.push([lineNo, indent, content]);
  }
  return parseKvLines(lines, diags);
}

/** Recursive core: parse one block, whose first line fixes the indent. */
function parseKvLines(lines: [number, number, string][], diags: Diag[]): FMap {
  const root: FMap = {};
  const base = lines[0]?.[1] ?? 0;
  let i = 0;
  while (i < lines.length) {
    const [lineNo, indent, content] = lines[i]!;
    if (indent > base) {
      diags.push({
        severity: "error",
        line: lineNo,
        message:
          "unexpected indentation — a nested block needs `key:` with no value on its parent line",
      });
      // Skip the stray line and anything at its (deeper) level.
      i += 1;
      while (i < lines.length && lines[i]![1] >= indent) i += 1;
      continue;
    }
    const idx = content.indexOf(":");
    if (idx === -1) {
      diags.push({ severity: "error", line: lineNo, message: "expected `key: value`" });
      i += 1;
      continue;
    }
    const key = content.slice(0, idx).trim();
    const raw = content.slice(idx + 1).trim();
    if (!/^[A-Za-z][A-Za-z0-9_]*(\.[A-Za-z][A-Za-z0-9_]*)*$/.test(key)) {
      diags.push({
        severity: "error",
        line: lineNo,
        message: `invalid key \`${key}\` — lowercase words, optionally dotted`,
      });
      i += 1;
      continue;
    }
    if (!raw) {
      // `key:` — a nested block when deeper lines follow, an error when
      // nothing does.
      const childStart = i + 1;
      let childEnd = childStart;
      while (childEnd < lines.length && lines[childEnd]![1] > indent) childEnd += 1;
      if (childEnd > childStart) {
        const child = parseKvLines(lines.slice(childStart, childEnd), diags);
        if (root[key] !== undefined) {
          diags.push({ severity: "error", line: lineNo, message: `\`${key}\` is set more than once` });
        } else {
          root[key] = child;
        }
        i = childEnd;
        continue;
      }
      diags.push({ severity: "error", line: lineNo, message: `\`${key}\` has an empty value` });
      i += 1;
      continue;
    }
    let value: FValue;
    if (raw.startsWith("{") || raw.startsWith("[")) {
      try {
        value = JSON.parse(raw) as FValue;
      } catch (e) {
        diags.push({ severity: "error", line: lineNo, message: `\`${key}\`: invalid JSON: ${e}` });
        i += 1;
        continue;
      }
    } else {
      value = parseScalar(raw);
    }
    // Dotted insert with dup/conflict detection.
    const segs = key.split(".");
    let cur = root;
    let ok = true;
    for (const seg of segs.slice(0, -1)) {
      if (cur[seg] === undefined) cur[seg] = {};
      if (typeof cur[seg] !== "object" || Array.isArray(cur[seg])) {
        diags.push({
          severity: "error",
          line: lineNo,
          message: `\`${key}\` conflicts: \`${seg}\` is already a plain value`,
        });
        ok = false;
        break;
      }
      cur = cur[seg] as FMap;
    }
    if (!ok) {
      i += 1;
      continue;
    }
    const last = segs[segs.length - 1]!;
    if (cur[last] !== undefined) {
      diags.push({ severity: "error", line: lineNo, message: `\`${key}\` is set more than once` });
      i += 1;
      continue;
    }
    cur[last] = value;
    i += 1;
  }
  return root;
}

// ── scalars / helpers ──────────────────────────────────────────────────────

const DUR_RE = /^(\d+)([smhd])$/;

export function parseDuration(raw: string): number | null {
  const m = raw.match(DUR_RE);
  if (!m) return null;
  const n = parseInt(m[1]!, 10);
  return n * ({ s: 1, m: 60, h: 3600, d: 86400 } as const)[m[2] as "s" | "m" | "h" | "d"];
}

export function checkCron(expr: string): string | null {
  const t = expr.trim();
  if (t.startsWith("@")) return null;
  const fields = t.split(/\s+/);
  if (fields.length !== 5 && fields.length !== 6 && fields.length !== 7) {
    return `cron needs 5 fields (min hour dom month dow), 6, or 7 — got ${fields.length}`;
  }
  return null;
}

function getStr(m: FMap, k: string): string | undefined {
  const v = m[k];
  return typeof v === "string" && v.trim() ? v.trim() : undefined;
}
function getDur(m: FMap, k: string, diags: Diag[], ctx: string): number | undefined {
  const raw = getStr(m, k);
  if (raw === undefined) return undefined;
  const secs = parseDuration(raw);
  if (secs === null) {
    diags.push({ severity: "error", message: `${ctx}: \`${k}\`: invalid duration (e.g. \`15m\`)` });
    return undefined;
  }
  return secs;
}
function warnUnknown(m: FMap, known: string[], ctx: string, diags: Diag[]): void {
  for (const k of Object.keys(m)) {
    if (!known.includes(k)) {
      diags.push({ severity: "warning", message: `${ctx}: unknown key \`${k}\` (ignored)` });
    }
  }
}

// ── actions ────────────────────────────────────────────────────────────────

export function parseActions(
  v: FValue | undefined,
  ctx: string,
  diags: Diag[],
  depth = 0,
): ActionRef[] {
  if (v === undefined) return [];
  const items = Array.isArray(v) ? v : [v];
  const out: ActionRef[] = [];
  for (const item of items) {
    const parsed = parseAction(item, ctx, diags, depth);
    if (parsed) out.push(parsed);
  }
  return out;
}

export interface ActionRef {
  scripts: string[];
  templates: string[];
  /** `js` action targets (`js/<name>.js|.ts` program paths). */
  programs: string[];
  positivePoints: boolean;
}

function parseAction(v: FValue, ctx: string, diags: Diag[], depth: number): ActionRef | null {
  const empty: ActionRef = { scripts: [], templates: [], programs: [], positivePoints: false };
  if (typeof v !== "object" || Array.isArray(v)) {
    diags.push({ severity: "error", message: `${ctx} must be an action object with a \`type\`` });
    return null;
  }
  const m = v as FMap;
  const type = m["type"];
  const sub = `${ctx} (${type})`;
  switch (type) {
    case "points": {
      const delta = m["delta"];
      if (typeof delta !== "number") {
        diags.push({ severity: "error", message: `${sub}: \`delta\` must be a number` });
        return null;
      }
      warnUnknown(m, ["type", "delta"], sub, diags);
      return { ...empty, positivePoints: delta > 0 };
    }
    case "task": {
      const template = getStr(m, "template");
      if (!template) {
        diags.push({ severity: "error", message: `${sub}: \`template\` is required` });
        return null;
      }
      if (template.includes("..")) {
        diags.push({
          severity: "error",
          message: `${sub}: \`template\` must be a task name or \`tasks/<name>.js|.ts\` path`,
        });
        return null;
      }
      warnUnknown(m, ["type", "template"], sub, diags);
      return { ...empty, templates: [template] };
    }
    case "script": {
      const src = getStr(m, "src");
      if (!src || !src.toLowerCase().endsWith(".xml")) {
        diags.push({
          severity: "error",
          message: `${sub}: \`src\` is required and must point to a \`.xml\` script`,
        });
        return null;
      }
      warnUnknown(m, ["type", "src"], sub, diags);
      return { ...empty, scripts: [src] };
    }
    case "notification": {
      if (!getStr(m, "text")) {
        diags.push({ severity: "error", message: `${sub}: \`text\` is required` });
        return null;
      }
      warnUnknown(m, ["type", "text"], sub, diags);
      return empty;
    }
    case "agent": {
      if (!getStr(m, "message")) {
        diags.push({ severity: "error", message: `${sub}: \`message\` is required` });
        return null;
      }
      warnUnknown(m, ["type", "message"], sub, diags);
      return empty;
    }
    case "js": {
      const src = getStr(m, "src");
      // Programs live at `js/<name>.js` or `js/<name>.ts` (subdirs fine) —
      // anything else would blur the line against routines/tasks/scripts.
      const lower = (src ?? "").toLowerCase();
      if (!src || src.includes("..") || !src.startsWith("js/") ||
          !(lower.endsWith(".js") || lower.endsWith(".ts"))) {
        diags.push({
          severity: "error",
          message: `${sub}: \`src\` must be a \`js/<name>.js\` or \`js/<name>.ts\` program path`,
        });
        return null;
      }
      warnUnknown(m, ["type", "src"], sub, diags);
      return { ...empty, programs: [src] };
    }
    case "exemption": {
      const dur = getStr(m, "duration");
      if (!dur || parseDuration(dur) === null) {
        diags.push({ severity: "error", message: `${sub}: \`duration\` is required (e.g. \`24h\`)` });
        return null;
      }
      const scope = String(m["scope"] ?? "");
      // Habits folded into task templates (the goal grammar): their
      // failure-side protections live under `tasks` now — say so instead
      // of a bare rejection (mirrors format.rs).
      if (scope === "habits") {
        diags.push({
          severity: "error",
          message: `${sub}: \`scope\` habits no longer exists — goal templates are tasks, so their day-end failures are covered by \`tasks\``,
        });
        return null;
      }
      if (!["routines", "tasks", "all"].includes(scope)) {
        diags.push({
          severity: "error",
          message: `${sub}: \`scope\` must be routines, tasks, or all (got \`${scope}\`)`,
        });
        return null;
      }
      warnUnknown(m, ["type", "duration", "scope"], sub, diags);
      return empty;
    }
    case "roulette": {
      if (depth >= 3) {
        diags.push({ severity: "error", message: `${sub}: roulette may not nest deeper than 3` });
        return null;
      }
      const outcomes = m["outcomes"];
      if (!Array.isArray(outcomes) || outcomes.length < 2) {
        diags.push({
          severity: "error",
          message: `${sub}: \`outcomes\` must be an array of { weight, action } with ≥ 2 entries`,
        });
        return null;
      }
      const ref: ActionRef = { ...empty };
      let total = 0;
      for (const o of outcomes) {
        if (typeof o !== "object" || Array.isArray(o)) continue;
        const om = o as FMap;
        const w = om["weight"] ?? 1;
        if (typeof w !== "number" || w < 0) {
          diags.push({ severity: "error", message: `${sub}: weights must be ≥ 0` });
          continue;
        }
        total += w;
        const inner = parseAction(om["action"], `${sub} outcome`, diags, depth + 1);
        if (inner) {
          ref.scripts.push(...inner.scripts);
          ref.templates.push(...inner.templates);
          ref.programs.push(...inner.programs);
          ref.positivePoints ||= inner.positivePoints;
        }
      }
      if (total === 0) {
        diags.push({ severity: "error", message: `${sub}: total weight is 0` });
        return null;
      }
      return ref;
    }
    default:
      diags.push({
        severity: "error",
        message: `${ctx}: unknown action type \`${type}\` — use points, task, script, notification, exemption, roulette, agent, js`,
      });
      return null;
  }
}

// ── containers ─────────────────────────────────────────────────────────────

export interface ParsedContainer {
  /** `.xml` script references: quoted `.xml` strings in the body + script actions. */
  scripts: string[];
  templates: string[];
  programs: string[];
}

/** A leftover `format:` key warns — the extension marks the file type. */
function checkNoFormatKey(m: FMap, diags: Diag[]): void {
  if (m["format"] !== undefined) {
    diags.push({
      severity: "warning",
      message: "`format:` no longer exists — the .js/.ts extension marks the file type; remove the key",
    });
  }
}

function parseLimit(m: FMap, diags: Diag[]): boolean {
  const limit = m["limit"];
  if (limit === undefined) return false;
  if (typeof limit !== "object" || Array.isArray(limit)) {
    diags.push({ severity: "error", message: '`limit` must be a map like { "daily": 1 }' });
    return true;
  }
  const lm = limit as FMap;
  const daily = lm["daily"];
  const total = lm["total"];
  if (daily === undefined && total === undefined) {
    diags.push({ severity: "error", message: "`limit` needs `daily` and/or `total`" });
  }
  for (const [k, v] of [["daily", daily], ["total", total]] as const) {
    if (v !== undefined && (typeof v !== "number" || v < 1)) {
      diags.push({ severity: "error", message: `\`limit.${k}\` must be ≥ 1` });
    }
  }
  return true;
}

function validateTimeouts(m: FMap, diags: Diag[]): ActionRef[] {
  const refs: ActionRef[] = [];
  const timeouts = m["timeouts"];
  if (timeouts === undefined) return refs;
  if (!Array.isArray(timeouts)) {
    diags.push({
      severity: "error",
      message: '`timeouts` must be an array of { "after": <duration>, "action": {...} }',
    });
    return refs;
  }
  let prev = 0;
  for (let i = 0; i < timeouts.length; i++) {
    const t = timeouts[i]!;
    const ctx = `\`timeouts\`[${i}]`;
    if (typeof t !== "object" || Array.isArray(t)) {
      diags.push({ severity: "error", message: `${ctx} must be { after, action }` });
      continue;
    }
    const tm = t as FMap;
    const after = getDur(tm, "after", diags, ctx) ?? -1;
    if (after < 0) continue;
    if (after < prev) {
      diags.push({
        severity: "warning",
        message: "`timeouts` entries are not in ascending `after` order",
      });
    }
    prev = after;
    refs.push(...parseActions(tm["action"], `${ctx}.action`, diags));
  }
  return refs;
}

/** The `goal:` block of a task template, validated (mirrors parse_goal). */
export function parseGoal(
  m: FMap,
  diags: Diag[],
): { hasGoal: true } | { hasGoal: false } | null {
  const goal = m["goal"];
  if (goal === undefined) return { hasGoal: false };
  if (typeof goal !== "object" || Array.isArray(goal)) {
    diags.push({
      severity: "error",
      message:
        "`goal` must be a map (every/type + count or minutes), e.g.\ngoal:\n  every: day\n  type: min\n  count: 3",
    });
    return null;
  }
  const g = goal as FMap;
  const every = g["every"];
  if (every !== undefined && every !== "day") {
    diags.push({ severity: "error", message: "`goal`: `every` must be `day` (the only recurrence unit for now)" });
    return null;
  }
  const type = g["type"];
  if (type !== "min" && type !== "max") {
    diags.push({
      severity: "error",
      message: "`goal`: `type` is required and must be `min` (reach the target) or `max` (stay under it)",
    });
    return null;
  }
  const count = g["count"];
  const minutes = g["minutes"];
  if (count !== undefined && minutes !== undefined) {
    diags.push({
      severity: "error",
      message: "`goal`: `count` and `minutes` are mutually exclusive — pick one unit",
    });
    return null;
  }
  for (const [k, v] of [["count", count], ["minutes", minutes]] as const) {
    if (v !== undefined && (typeof v !== "number" || v < 0)) {
      diags.push({ severity: "error", message: `\`goal\`: \`${k}\` must be ≥ 0` });
      return null;
    }
  }
  if (count === undefined && minutes === undefined) {
    diags.push({ severity: "error", message: "`goal` needs `count` or `minutes` as the daily target" });
    return null;
  }
  warnUnknown(g, ["every", "type", "count", "minutes"], "`goal`", diags);
  return { hasGoal: true };
}

/** Parse a `routines/*.js|.ts` file (comment front-matter + module body). */
export function validateRoutine(
  content: string,
  diags: Diag[],
  /** `.ts` bodies are TypeScript — the app typechecks and strips them;
   * this CLI only parses the grammar. */
  ext: ".js" | ".ts" = ".js",
): ParsedContainer | null {
  const split = splitJsFrontmatter(content);
  if (split.kind === "missing") {
    diags.push({
      severity: "error",
      message: "routine has no front-matter — the first line must be exactly `/*---`",
    });
    return null;
  }
  if (split.kind === "unterminated") {
    diags.push({
      severity: "error",
      message: "routine front-matter is never closed — add a line that is exactly `---*/`",
    });
    return null;
  }
  const { fm, body } = split;
  const m = parseKv(fm, 2, diags);
  checkNoFormatKey(m, diags);
  if (!getStr(m, "title")) diags.push({ severity: "error", message: "routine: `title` is required" });
  const schedule = getStr(m, "schedule");
  if (schedule) {
    const err = checkCron(schedule);
    if (err) diags.push({ severity: "error", message: `routine: ${err}` });
  }
  getDur(m, "timeframe", diags, "routine");
  getDur(m, "cooldown", diags, "routine");
  const success = parseActions(m["success"], "`success`", diags);
  const failure = parseActions(m["failure"], "`failure`", diags);
  const hasLimit = parseLimit(m, diags);
  warnUnknown(
    m, ["title", "schedule", "timeframe", "success", "failure", "cooldown", "limit"],
    "routine", diags,
  );
  if (!schedule && success.some((a) => a.positivePoints) && !hasLimit) {
    diags.push({
      severity: "warning",
      message:
        "on-demand routine awards positive points but sets no `limit` — the default `daily: 1` applies",
    });
  }
  if (!body.trim()) diags.push({ severity: "warning", message: "routine body is empty" });
  if (ext === ".ts") {
    // TypeScript body: grammar-only here; the app typechecks it (strict,
    // erasable syntax only) against docs/internal/tm.d.ts and strips
    // types before run.
  } else {
    checkJsSyntax(body, jsBodyFirstLine(fm), diags);
  }
  return {
    scripts: [...scriptSrcsInBody(body), ...success.flatMap((a) => a.scripts), ...failure.flatMap((a) => a.scripts)],
    templates: [...success.flatMap((a) => a.templates), ...failure.flatMap((a) => a.templates)],
    programs: [...success.flatMap((a) => a.programs), ...failure.flatMap((a) => a.programs)],
  };
}

/** Parse a `tasks/*.js|.ts` file (routines' contract + the `goal:` block). */
export function validateTask(
  content: string,
  diags: Diag[],
  ext: ".js" | ".ts" = ".js",
): ParsedContainer & { hasGoal: boolean } | null {
  const split = splitJsFrontmatter(content);
  if (split.kind === "missing") {
    diags.push({
      severity: "error",
      message: "task template has no front-matter — the first line must be exactly `/*---`",
    });
    return null;
  }
  if (split.kind === "unterminated") {
    diags.push({
      severity: "error",
      message: "task front-matter is never closed — add a line that is exactly `---*/`",
    });
    return null;
  }
  const { fm, body } = split;
  const m = parseKv(fm, 2, diags);
  checkNoFormatKey(m, diags);
  if (!getStr(m, "title")) diags.push({ severity: "error", message: "task: `title` is required" });
  getDur(m, "timeframe", diags, "task");
  getDur(m, "max_timeout", diags, "task");
  const goal = parseGoal(m, diags);
  const hasGoal = goal?.hasGoal ?? false;
  const success = parseActions(m["success"], "`success`", diags);
  const failure = parseActions(m["failure"], "`failure`", diags);
  const timeoutRefs = validateTimeouts(m, diags);
  warnUnknown(
    m, ["title", "description", "timeframe", "timeouts", "max_timeout", "goal", "success", "failure"],
    "task", diags,
  );
  if (ext === ".ts") {
    // TypeScript body: grammar-only here; the app typechecks it (strict,
    // erasable syntax only) against docs/internal/tm.d.ts and strips
    // types before run.
  } else {
    checkJsSyntax(body, jsBodyFirstLine(fm), diags);
  }
  return {
    hasGoal,
    scripts: [
      ...scriptSrcsInBody(body),
      ...success.flatMap((a) => a.scripts),
      ...failure.flatMap((a) => a.scripts),
      ...timeoutRefs.flatMap((a) => a.scripts),
    ],
    templates: [
      ...success.flatMap((a) => a.templates),
      ...failure.flatMap((a) => a.templates),
      ...timeoutRefs.flatMap((a) => a.templates),
    ],
    programs: [
      ...success.flatMap((a) => a.programs),
      ...failure.flatMap((a) => a.programs),
    ],
  };
}

/**
 * Whether a task file carries a `goal:` block (the reference checker
 * rejects `task` actions pointing at goal templates — a file wears one
 * hat). Grammar-level parse only; diagnostics land in `diags`.
 */
export function taskHasGoal(content: string, diags: Diag[]): boolean {
  const split = splitJsFrontmatter(content);
  if (split.kind !== "block") return false;
  const m = parseKv(split.fm, 2, diags);
  return parseGoal(m, diags)?.hasGoal ?? false;
}

/**
 * Parse a `js/*.js|.ts` program: `title` and nothing else — programs
 * have no scheduling and no actions, and the routine grammar speaking
 * on one is an ERROR (the author expected this file to be scheduled).
 *
 * A file under `js/` WITHOUT front-matter is NOT flagged: the app's
 * validator never walks `js/` (only `js`-action references are checked,
 * for existence), and a plain module file there may be a helper imported
 * by bodies — the module loader requires no front-matter. A file WITH a
 * front-matter block IS grammar-checked, because a `js` action on it
 * would run `parse_program` at start and reject the scheduling keys.
 */
export function validateProgram(content: string, diags: Diag[], ext: ".js" | ".ts" = ".js"): ParsedContainer | null {
  const split = splitJsFrontmatter(content);
  if (split.kind === "missing") {
    return null; // not a program — possibly an imported helper module
  }
  if (split.kind === "unterminated") {
    diags.push({
      severity: "error",
      message: "program front-matter is never closed — add a line that is exactly `---*/`",
    });
    return null;
  }
  const { fm, body } = split;
  const m = parseKv(fm, 2, diags);
  for (const key of ["schedule", "success", "failure", "timeframe", "cooldown", "limit"]) {
    if (m[key] !== undefined) {
      diags.push({
        severity: "error",
        message: `\`${key}\` does not exist on programs — programs have no scheduling and no actions; they run when an action starts them or the user runs them`,
      });
    }
  }
  if (!getStr(m, "title")) diags.push({ severity: "error", message: "program: `title` is required" });
  warnUnknown(m, ["title"], "program", diags);
  if (!body.trim()) diags.push({ severity: "warning", message: "program body is empty" });
  if (ext === ".js") checkJsSyntax(body, jsBodyFirstLine(fm), diags);
  return { scripts: scriptSrcsInBody(body), templates: [], programs: [] };
}

/**
 * A `title`-and-NOTHING-else body — what screens and the onboarding script
 * share: no scheduling, no occurrence, no actions. ANY key other than
 * `title` is an error (stricter than programs, which only warn on
 * non-scheduling keys). `what` names the file in messages, `plural` is the
 * message's subject, `role` the reason the scheduling keys are wrong.
 */
function validateTitleOnly(
  content: string,
  diags: Diag[],
  ext: ".js" | ".ts",
  what: "screen" | "onboarding script",
  plural: "screens" | "onboarding scripts",
  role: string,
): ParsedContainer | null {
  const split = splitJsFrontmatter(content);
  if (split.kind === "missing") {
    diags.push({
      severity: "error",
      message: `${what} has no front-matter — the first line must be exactly \`/*---\``,
    });
    return null;
  }
  if (split.kind === "unterminated") {
    diags.push({
      severity: "error",
      message: `${what} front-matter is never closed — add a line that is exactly \`---*/\``,
    });
    return null;
  }
  const { fm, body } = split;
  const m = parseKv(fm, 2, diags);
  const scheduling = ["schedule", "success", "failure", "timeframe", "cooldown", "limit"];
  for (const key of Object.keys(m)) {
    if (scheduling.includes(key)) {
      diags.push({ severity: "error", message: `\`${key}\` does not exist on ${plural} — ${role}` });
    } else if (key !== "title") {
      diags.push({
        severity: "error",
        message: `\`${key}\` does not exist on ${plural} — ${what} front-matter is \`title\` and nothing else`,
      });
    }
  }
  if (!getStr(m, "title")) diags.push({ severity: "error", message: `${what}: \`title\` is required` });
  if (ext === ".js") checkJsSyntax(body, jsBodyFirstLine(fm), diags);
  return { scripts: scriptSrcsInBody(body), templates: [], programs: [] };
}

/**
 * Parse a `screens/*.js|.ts` screen: `title` and NOTHING else. Screens are
 * stay-mounted UI surfaces: the body never resolves and is torn down on
 * navigation.
 */
export function validateScreen(content: string, diags: Diag[], ext: ".js" | ".ts" = ".js"): ParsedContainer | null {
  return validateTitleOnly(
    content,
    diags,
    ext,
    "screen",
    "screens",
    "a screen has no scheduling, no occurrence, and no actions; it stays mounted until the user navigates away",
  );
}

/**
 * Parse the framework's onboarding script — `base/agent_files/onboarding.js`
 * (or `.ts`), which the base install lands at the sandbox root as
 * `onboarding.js`. The screen grammar: it runs when a framework is installed
 * and from Settings' "Run setup", never on a schedule, with no actions. It
 * is the one body that may import `tm:setup`; this CLI does not resolve
 * imports (the app's loader does), it checks the grammar and the body.
 */
export function validateOnboardingScript(
  content: string,
  diags: Diag[],
  ext: ".js" | ".ts" = ".js",
): ParsedContainer | null {
  return validateTitleOnly(
    content,
    diags,
    ext,
    "onboarding script",
    "onboarding scripts",
    "an onboarding script has no scheduling, no occurrence, and no actions; it runs when a framework is installed or the user runs its setup",
  );
}

// ── item types ──────────────────────────────────────────────────────────────

const META_KINDS = ["number", "string", "bool"];

function isPlainObject(v: unknown): v is { [k: string]: unknown } {
  return typeof v === "object" && v !== null && !Array.isArray(v);
}

/** Whether a JSON value reads as a metadata field kind (the app's `coerce`). */
function readsAsKind(v: unknown, kind: string): boolean {
  if (kind === "number") {
    return (typeof v === "number" && Number.isFinite(v)) ||
      (typeof v === "string" && Number.isFinite(Number(v.trim())));
  }
  if (kind === "bool") {
    return typeof v === "boolean" ||
      (typeof v === "string" && ["true", "yes", "1", "false", "no", "0"].includes(v.trim().toLowerCase()));
  }
  return typeof v === "string" || typeof v === "number" || typeof v === "boolean";
}

/**
 * `item_types.json` — the typed inventory vocabulary a framework declares
 * (`base/agent_files/item_types.json`): `{ "types": [...] }`, or a bare
 * array. Mirrors the app's tolerant loader (`src-tauri/src/item_types.rs`);
 * what that loader only reports, this reports as errors — it is the
 * author's one chance to see every problem before packaging.
 *
 * Returns whether the file had the overall shape (so a caller can go on to
 * use the types).
 */
export function validateItemTypes(json: unknown, diags: Diag[]): boolean {
  const error = (message: string) => diags.push({ severity: "error", message });
  let entries: unknown[];
  if (Array.isArray(json)) {
    entries = json;
  } else if (isPlainObject(json) && Array.isArray(json.types)) {
    entries = json.types;
  } else {
    error(
      !isPlainObject(json)
        ? "expected an object with a `types` array (or a bare array of types)"
        : json.types === undefined
          ? "expected a `types` array (or a bare array of types)"
          : "`types` must be an array",
    );
    return false;
  }

  const index = new Map<string, number>(); // id → position among the kept types
  const kept: { id: string; parent: string | null }[] = [];
  entries.forEach((entry, i) => {
    const at = `type #${i + 1}`;
    if (!isPlainObject(entry)) {
      error(`${at} is not a type definition`);
      return;
    }
    const id = typeof entry.id === "string" ? entry.id.trim() : "";
    if (!id) {
      error(`${at} has no \`id\``);
      return;
    }
    if (id === "other") {
      error(
        "type `other` is implicit (every item can be `other`) — it cannot be declared",
      );
      return;
    }
    if (index.has(id)) {
      error(`type \`${id}\` is declared twice — keeping the first`);
      return;
    }
    index.set(id, kept.length);

    if (
      (entry.name !== undefined && typeof entry.name !== "string") ||
      (entry.description !== undefined && typeof entry.description !== "string") ||
      (entry.parent !== undefined && entry.parent !== null && typeof entry.parent !== "string")
    ) {
      error(`type \`${id}\`: \`name\`, \`description\` and \`parent\` must be strings`);
    }
    if (
      entry.tags !== undefined &&
      (!Array.isArray(entry.tags) || entry.tags.some((t) => typeof t !== "string"))
    ) {
      error(`type \`${id}\`: \`tags\` must be an array of strings`);
    }
    const fieldIds = new Set<string>();
    if (entry.metadata !== undefined) {
      if (!Array.isArray(entry.metadata)) {
        error(`type \`${id}\`: \`metadata\` must be an array of fields`);
      } else {
        entry.metadata.forEach((field, j) => {
          const fat = `metadata field #${j + 1} of type \`${id}\``;
          if (!isPlainObject(field)) {
            error(`${fat} is not a field`);
            return;
          }
          const fid = typeof field.id === "string" ? field.id.trim() : "";
          if (!fid) {
            error(`${fat} has no \`id\``);
            return;
          }
          const kind = typeof field.type === "string" ? field.type.trim().toLowerCase() : "";
          if (!META_KINDS.includes(kind)) {
            error(
              `metadata field \`${fid}\` of type \`${id}\`: \`type\` must be number, string or bool (found \`${kind}\`)`,
            );
            return;
          }
          if (fieldIds.has(fid)) {
            error(`metadata field \`${fid}\` of type \`${id}\` is declared twice — keeping the first`);
            return;
          }
          fieldIds.add(fid);
          const opt = (key: string, is: (v: unknown) => boolean, what: string) => {
            if (field[key] !== undefined && field[key] !== null && !is(field[key])) {
              error(`metadata field \`${fid}\` of type \`${id}\`: \`${key}\` must be ${what}`);
            }
          };
          opt("label", (v) => typeof v === "string", "a string");
          opt("unit", (v) => typeof v === "string", "a string");
          opt("required", (v) => typeof v === "boolean", "a boolean");
          opt("min", (v) => typeof v === "number" && Number.isFinite(v), "a number");
          opt("max", (v) => typeof v === "number" && Number.isFinite(v), "a number");
          if (
            typeof field.min === "number" && typeof field.max === "number" &&
            field.min > field.max
          ) {
            error(`metadata field \`${fid}\` of type \`${id}\`: min ${field.min} is above max ${field.max}`);
          }
          if (
            field.default !== undefined && field.default !== null &&
            !readsAsKind(field.default, kind)
          ) {
            error(
              `metadata field \`${fid}\` of type \`${id}\`: default ${JSON.stringify(field.default)} is not a ${kind}`,
            );
          }
        });
      }
    }
    kept.push({
      id,
      parent: typeof entry.parent === "string" && entry.parent.trim() ? entry.parent.trim() : null,
    });
  });

  // Parent links: an unknown parent and a cycle are both errors.
  const byId = new Map(kept.map((t) => [t.id, t]));
  for (const type of kept) {
    if (type.parent === null) continue;
    if (type.parent === type.id) {
      error(`type \`${type.id}\` is its own parent`);
    } else if (!byId.has(type.parent)) {
      error(`type \`${type.id}\`: parent \`${type.parent}\` is not a type`);
    }
  }
  for (const start of kept) {
    const seen = new Set<string>([start.id]);
    let cur = start;
    while (cur.parent !== null && byId.has(cur.parent)) {
      if (seen.has(cur.parent)) {
        error(
          `type \`${start.id}\`: the \`parent\` chain forms a cycle at \`${cur.parent}\``,
        );
        break;
      }
      seen.add(cur.parent);
      cur = byId.get(cur.parent)!;
    }
  }
  return true;
}

export function validateStore(content: string, diags: Diag[]): ParsedContainer | null {
  let parsed: unknown;
  try {
    parsed = JSON.parse(content);
  } catch (e) {
    diags.push({ severity: "error", message: `invalid JSON: ${e}` });
    return null;
  }
  if (typeof parsed !== "object" || parsed === null || Array.isArray(parsed)) {
    diags.push({ severity: "error", message: "store entry must be a JSON object" });
    return null;
  }
  const m = parsed as FMap;
  if (!getStr(m, "title")) {
    diags.push({ severity: "warning", message: "store entry has no `title`" });
  }
  const price = m["price"];
  if (typeof price !== "number" || price < 0) {
    diags.push({ severity: "error", message: "`price` is required (number ≥ 0)" });
  }
  const stock = m["stock"];
  if (stock !== undefined && (typeof stock !== "number" || stock < 0)) {
    diags.push({ severity: "error", message: "`stock` must be ≥ 0" });
  }
  const restock = getStr(m, "restock");
  if (restock) {
    const err = checkCron(restock);
    if (err) diags.push({ severity: "error", message: err });
  }
  if (m["action"] === undefined) {
    diags.push({ severity: "error", message: "`action` is required (object or array)" });
  }
  const actions = parseActions(m["action"], "`action`", diags);
  warnUnknown(m, ["title", "description", "price", "stock", "restock", "action"], "store entry", diags);
  return {
    scripts: actions.flatMap((a) => a.scripts),
    templates: actions.flatMap((a) => a.templates),
    programs: actions.flatMap((a) => a.programs),
  };
}
