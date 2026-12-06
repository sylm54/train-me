---
description: Feature-file grammar — comment front matter + ES-module bodies for routines, tasks (with goal blocks), programs, screens and the onboarding script; JSON store entries and item types; the action vocabulary; engine semantics.
---

# Feature Files

The single grammar: **feature files are script files with a comment
front-matter block** — `routines/*`, `tasks/*` (optionally goal
templates), `js/*` (programs), `screens/*`, and the framework's setup
script `onboarding.js` — `.js`, or `.ts` TypeScript. The body is an ES
module driving the run through the `tm:` module imports (see
`docs/internal/runtime-api.md`; the typed contract is
`docs/internal/tm.d.ts`). Store entries and item types are JSON.

Worked examples of every file type live in `examples/`. After authoring,
run `validate_files` and fix every `error`.

## Comment front matter

The file's **first line is exactly `/*---`**; the block ends with the
first line that is exactly `---*/`. The interior is `key: value` lines
(full-line `#` comments allowed; duplicates are errors; unknown keys are
warnings unless a container says otherwise). Everything after the
closing line is the **raw body**, executed verbatim.

Values are scalars (`text`, `15`, `true`), inline JSON (`{ ... }`,
`[ ... ]`), or dotted keys addressing into nested maps
(`success.type: points` + `success.delta: 15` = inline JSON). Durations
are integer + unit (`30s`, `15m`, `4h`, `2d` — front matter only; the
JS `wait()` takes plain seconds). Cron is classic 5-field or 6-field,
`@daily`-style shorthands accepted.

```js
/*---
title: Morning voice & posture drill
schedule: 0 8 * * *
timeframe: 45m
success: { "type": "points", "delta": 15 }
failure: { "type": "task", "template": "punishment-light" }
---*/
import { show, wait } from "tm:ui";
import { vars } from "tm:data";
// body: an ES module — see docs/internal/runtime-api.md
```

`.ts` bodies are TypeScript: typechecked (strict, erasable syntax only)
against `docs/internal/tm.d.ts` and sandbox siblings, then the types are
stripped and the emit runs. Bodies may also import their own sandbox
files — every import re-evaluates per run.

## Routines — `routines/*.js|.ts`

| Key | Type | Notes |
| --- | ---- | ----- |
| `title` | string | required |
| `schedule` | cron | absent = **on-demand** |
| `timeframe` | duration | completion window after start |
| `success` | action(s) | fired when the body resolves |
| `failure` | action(s) | fired on throw / `fail()` / give-up / lapse |
| `cooldown` | duration | on-demand: min time between **starts** |
| `limit` | `{daily, total}` | on-demand: caps on successful completions |

- **Scheduled**: succeeds only if started inside its schedule window and
  the body resolved within `timeframe` (when set); otherwise the failure
  actions fire. Today's timeline shows the window when it opens; you
  start the run from there.
- **On-demand**: a `limit`-less routine is treated as
  `limit: { daily: 1 }` — the validator warns when one awards positive
  points without an explicit `limit`.

## Tasks — `tasks/*.js|.ts`

Session templates. An *instance* is created by the `task` action or by
you; instances carry their own deadline and idempotency key.

| Key | Type | Notes |
| --- | ---- | ----- |
| `title` | string | required |
| `description` | string | shown on the assignment |
| `timeframe` | duration | completion window |
| `timeouts` | `[{ after: duration, action(s) }]` | escalation as the deadline lapses |
| `max_timeout` | duration | hard cap — the instance fails outright past it |
| `goal` | `{ every, type, count \| minutes }` | makes it a **goal template** (below) |
| `success` / `failure` | action(s) | |

`timeouts` entries must be in ascending `after` order (warning
otherwise); when an instance lapses, the largest elapsed `after` fires.

### Goal templates (`goal:` block)

A `goal:` block turns a task template into a **daily goal**:

```yaml
goal:
  every: day     # the only recurrence unit for now
  type: min      # min = reach the target; max = stay under it
  count: 3       # OR minutes: 40 — mutually exclusive; pick one unit
```

- **Goal + no body** — the zero-friction do-surface: Today renders a log
  button (count goals) or a minutes prompt (minutes goals). No session
  is ever started.
- **Goal + body** — the session marks progress on completion: count
  goals +1 per completed run, minutes goals + elapsed run minutes
  (clamped to one day's worth). Either surface just marks progress; the
  engine owns the per-day accounting (`goal_days`).
- `type: min`: success fires the moment the target is reached (once per
  day); an unreached day resolves failure at day-end (reconcile).
  `type: max`: any log past the target fails immediately (a prohibition
  is `type: max, count: 0`); staying under until day-end fires success.
- An active exemption resolves the day `exempt` instead of `failed`
  (streak-neutral).
- A `task` action may NOT reference a goal template — a file wears one
  hat; goal templates are logged or run, never assigned (validator
  error).
- Read a goal template's history from a body via
  `tm:data.goalProgress(template)`.

## Programs — `js/*.js|.ts`

General-purpose scripts with **no scheduling and no actions**:
front-matter is `title` and nothing else (a routine key like
`schedule`/`success`/`failure` on a program is an error). Programs are
**agent-only** — the user cannot see, start, or interact with them in
any way: nothing ever renders, and audio follows the no-surface rule (a
silent nominal clock). Two ways to run one:

- the `js` bash builtin — `js js/<name>.js [timeout_secs]` starts the
  program and waits for it to settle: exit 0 on success, the failure
  reason on exit 1, exit 124 when the timeout (default 600s, max 3600s)
  tears the run down. A running program blocks other bash commands —
  keep programs short; long-running work belongs in a routine.
- the `{ "type": "js", "src": "js/<name>.js|.ts" }` action —
  fire-and-forget from an action list, never waited on.

Settling is log-only (activity feature `program`) — programs never fire
success/failure actions. Use them for automation that isn't a session:
checks, generators, file reports.

```js
/*---
title: Nightly journal digest
---*/
import { readText, writeText, list } from "tm:fs";
import { log, notify } from "tm:ui";
import { runId } from "tm:data";
```

## Screens — `screens/*.js|.ts`

Stay-mounted UI surfaces: front-matter is `title` and NOTHING else (any
other key is an error — a screen has no scheduling, no occurrence, no
actions). The user opens one from Today's Screens section; the body
renders fresh, never resolves, and is torn down on navigation. Nothing
is recorded engine-side. Shape: `show` blocks, then loop on widget
events; poll engine data through `tm:data` + `wait` for live-ish
updates.

```js
/*---
title: Devotion dashboard
---*/
import { show } from "tm:ui";
import { points } from "tm:data";

while (true) {
  const { balance, series } = await points(7);
  await show("spark", { type: "chart", kind: "sparkline", data: series.map(p => p.delta) });
  await wait(60);
}
```

Opening a screen requires the app UI — there is no headless screen.

## Onboarding script — `onboarding.js` (sandbox root)

The framework's **setup script**. A framework package ships it as
`base/agent_files/onboarding.js`, so the base install lands it at the
sandbox root, and it starts by itself right after: it is what does all
of the setup — which optional parts to load, the user's profile and
preferences, listing the gear they own — and it runs again whenever the
user picks "Run setup" in Settings. Front matter is `title` and nothing
else (like a screen: no scheduling, no occurrence, no actions). It
always runs attached, the body resolving ends the setup (a throw ends it
with the reason shown), and nothing is rolled back.

It is an ordinary script with one extra module, **`tm:setup`** — the
only body that may import it:

```js
/*---
title: Set up your training
---*/
import { show } from "tm:ui";
import { parts, loaded, load, unload, writePrompt } from "tm:setup";

// Parts: only `base/` is installed until the script loads one.
const available = await parts();               // folders of the package besides base/
const installed = (await loaded()).map((p) => p.part); // what earlier runs left
const pick = await show("parts", {
  type: "multiselect", prompt: "Which modules should I install?",
  items: available, initial: installed,
});
const chosen = (await pick.done) ?? installed;
for (const part of installed) if (!chosen.includes(part)) await unload(part);
for (const part of chosen) await load(part);

// The user, through the ordinary question widgets.
const exp = await show("experience", { type: "rating", prompt: "How experienced are you?" });

// What they own: the inventory editor, typed by item_types.json.
const gear = await show("gear", { type: "items", prompt: "List what you own:" });

// The answers go where the agent reads them: the prompt files the system
// prompt embeds (`{{embed 'profile.md'}}`).
await writePrompt("profile.md", `# User profile\n\n- Experience: ${await exp.done} of 10\n`);
const inventory = await gear.done; // the stored items — tm:data.items() reads them later
```

- **Parts** — `load(part, filter?)` merges a part of the package into the
  live install and records it (a framework update re-applies the loaded
  parts); `unload(part, filter?)` takes a load back out. The optional
  **filter** is a destination-relative glob that loads a *slice* of a
  part (`rules/*.md` — that path in the prompt store or the sandbox
  alike; `prompts/rules/*.md` / `agent_files/hypnos/**` — one of them), so
  a part need not be split into many. Loading a part whole covers its
  earlier slices; `unload(part)` takes them all. Unloading what is not
  loaded is an error — check `loaded()` first.
- **Prompt files** — `listPrompts`, `readPrompt`, `writePrompt`,
  `appendPrompt`, `editPrompt(path, oldString, newString, { all? })`,
  `removePrompt` address the **prompt store** the way `tm:fs` addresses
  the sandbox. Sandbox files (what the agent itself reads and writes,
  pulled in by `{{include './FILE.md'}}`) still go through `tm:fs`.
- **Running again** — the script runs after every install and on every
  "Run setup": `loaded()` opens on what is installed, `writePrompt`
  replaces a file wholesale (safe to repeat), while `appendPrompt` and
  `editPrompt` need a guard (test the target first — `oldString` must
  occur exactly once unless `{ all: true }`).

`validate_files` checks `onboarding.js` like a screen: the `title`-only
front matter and a body that parses (or typechecks). A complete,
commented example: `examples/onboarding.js`.

## Item types — `item_types.json` (sandbox root)

The inventory is **typed**, and the framework decides the types. The file
declares each type's tags (its categories) and the metadata fields that
describe an item of it:

```json
{
  "types": [
    { "id": "toy", "name": "Toy", "description": "Something you play with.",
      "tags": ["quiet", "loud"],
      "metadata": [
        { "id": "size", "label": "Size", "type": "number", "unit": "cm", "min": 0 },
        { "id": "color", "label": "Color", "type": "string" },
        { "id": "favorite", "label": "Favorite", "type": "bool", "default": false } ] },
    { "id": "plug", "parent": "toy", "tags": ["insertable"],
      "metadata": [{ "id": "vibrates", "type": "bool", "default": false }] }
  ]
}
```

- An **item** is a `name`, a `description`, a `type`, the `tags` of that
  type it carries, and a `meta` value per metadata field. Adding one is
  picking the type and filling in its fields — the app builds the form.
- A `parent` makes the type **inherit** the parent's tags and fields (a
  field redefined by the child keeps the parent's slot).
- Field `type` is `number`, `string` or `bool`; optional `label` (default
  the id), `unit`, `min`/`max`, `default`, `required`.
- **`other`** always exists and is never declared: the free-form catch-all
  (any tags, any key/value `meta`). A framework without the file simply
  has an untyped inventory.
- The types drive the `items` widget, the Inventory tab,
  `tm:data.items()` / `itemTypes()` and the agent's `inventory` builtin
  (read-only). A broken file is reported, never fatal: what parses is
  used. Example: `examples/item_types.json`.

## Store — `store/*.json`

`title` (warned if missing), `price` (int ≥ 0, required), optional
`stock` (int ≥ 0) + `restock` cron, and `action` (required — same action
vocabulary).

## Actions

`success`, `failure`, `timeouts[].action`, and store `action` take one
action object or an array of them:

| Type | Fields | Effect |
| ---- | ------ | ------ |
| `points` | `delta: int` | give or take away points (balances may go negative) |
| `task` | `template: name` | assign a `tasks/<name>.js|.ts` instance (not a goal template) |
| `script` | `src: path.xml` | auto-play a short jingle when in-app; queued on Today otherwise |
| `notification` | `text: string` | in-app overlay; OS notification when the app is closed |
| `exemption` | `duration: dur.`, `scope: routines\|tasks\|all` | suspend failures and **protect streaks**; `all` is the blanket pause |
| `roulette` | `outcomes: [{ weight: int ≥ 0, action }]` | one weighted-random outcome fires (needs ≥ 2 outcomes, positive total weight; `weight: 0` disables; the draw is keyed to the occurrence — no re-rolls; nests ≤ 3 deep) |
| `agent` | `message: string` | wake you with `message` as the instruction |
| `js` | `src: js/<name>.js\|.ts` | start a program fire-and-forget |

`agent` is the ONLY way an engine failure reaches you; nothing wakes you
unless a feature file asks. Put it in `failure`/`timeouts` slots you
should react to, with a message that says what failed and what to do:

```yaml
failure: { "type": "agent", "message": "Evening drill lapsed — check the streak in activity.db, then reschedule or check in with the user." }
```

## Engine semantics

- **Initial Scheduling**: when creating a new routine set to be done at
  the current time, the engine schedules it for the next cron match (not
  the current one).
- **Never store stats in files** (streaks, counts, last-done) — the
  engine derives them. Read them from `tm:data` (`vars`, `occurrences`,
  `goalProgress`, `points`) instead, or write your own data to your own
  files via `tm:fs`/`tm:db` (namespaced by `runId` for one-shot runs).

## Validation summary

`validate_files` per file: front-matter block present/closed, `key: value`
parses, no duplicate keys, durations/cron well-formed, required fields
present, **the body parses as JavaScript** (module-goal, parse-only —
never executed) or **typechecks as TypeScript** (strict, erasable syntax
only, against `tm.d.ts` + sandbox siblings), action objects valid (known
type, roulette rules, exemption scope), references resolve (`script.src`
exists and lints clean, `task.template` maps to an existing non-goal
template, `js.src` maps to an existing program). The sandbox root's
`onboarding.js` is checked as the setup script (a `title`-only block
plus a valid body) and `item_types.json` as the item-type vocabulary
(every bad type or field reported). Warnings: unknown keys,
on-demand + positive points without explicit `limit`, non-ascending
`timeouts`, missing store `title`, empty body.

The validator does not execute bodies or check which `tm:` imports they
use — an unknown import or op fails at run time with a clear message.
Quoted `.xml` strings in bodies are a prerender *priority hint*, not a
validated reference.

## Where the details live

- The JS runtime: the `tm:` modules, widgets, the audio handle,
  zones/marks → `docs/internal/runtime-api.md`
- The typed import contract → `docs/internal/tm.d.ts`
- TTS markup for audio scripts (`<voice>`, `<pause>`, `<zone>`,
  `<mark>`, `<clip>`, the `@` expression language, …) →
  `docs/internal/tts-tags.md`
- Voice widget → `docs/internal/voice-training.md`; lock widget →
  `docs/internal/chastity.md`; file/DB rules, points/inventory/
  chastity/activity.db → `docs/internal/data.md`
- Canonical worked examples → `examples/` in your sandbox
