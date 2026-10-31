---
description: The JS runtime for feature bodies — ES modules importing the `tm:` modules (ui/audio/fs/db/data/agent), the widget catalog on the flow stage, the audio handle, and the headless/attached contract.
---

# The JS Runtime API

A routine/task/program/screen body is a plain **ES module** — top-level
`await` is real, `import`/`export` work — running on its own OS thread
inside the app's script runtime. There is no ambient object and no
wrapper: everything a body uses is an **import**.

```js
import { show, wait, fail, log } from "tm:ui";
import { play } from "tm:audio";
import { vars, runId } from "tm:data";
```

The typed contract of every import is
[`docs/internal/tm.d.ts`](tm.d.ts) — read it once, then let validation
keep you honest.

A `.ts` body is TypeScript: it is typechecked (strict) against
`docs/internal/tm.d.ts` and its sibling sandbox files by the app itself,
and the type annotations are STRIPPED before execution (erasable syntax
only: no enums, namespaces, or class parameter properties — the runtime
deletes types, it never lowers code; no DOM types — boa has none).
`import type { WidgetProps } from "tm:ui"` names the types of the
contract. Import your own sandbox files freely (`./util` — the `.js`
extension is optional — or `./util.ts` for a TypeScript sibling).
Validation reports type errors with your file's exact line numbers; a
run started with type errors fails with those diagnostics.

**Execution contract:**

- Bodies are **strict-mode** code (modules always are): implicit globals
  throw `ReferenceError`; `with`, octal literals, and duplicate
  parameter names are parse errors.
- Files under the sandbox root import each other normally. Every import
  re-evaluates per run; module top-level state never leaks across runs.
- Errors surface with file-absolute line numbers — exactly the lines
  your editor shows.
- **The body resolving finishes the run** — the container's `success`
  actions fire. **Throwing, or calling `fail(reason)`, fails the run** —
  the `failure` actions fire, the reason is logged (activity feature
  `session`) and shown on the outcome screen. A `fail()` the script
  catches still fails the run — the first `fail` wins.
- **Give up** (always available in the runner UI to the user) tears the
  run down — pending calls never settle — and fails the run honestly.
- **Headless runs** (no webview — e.g. the Android cold path) degrade
  the UI surface deterministically: `show` resolves to a stub handle for
  an already-gone widget (`w.done`/`w.once` resolve `null` immediately),
  `hide` no-ops, `notify` only logs, and audio plays on a silent nominal
  clock (prerendered manifests only — a stale manifest fails with a
  clear message). Branch on `attached` instead of guessing.
- A run torn down on navigation drops the whole context — pending
  promises never settle. Keep bodies restartable (an in-progress session
  resumes from Today, restarting from the top).

## The `tm:` modules

| Module | Exports |
| ------ | ------- |
| `tm:ui` | `wait`, `show`, `hide`, `notify`, `fail`, `log`, `attached`, the widget types |
| `tm:audio` | `prepare`, `play` → `AudioHandle` |
| `tm:fs` | `readText`, `writeText`, `appendText`, `readBytes`, `writeBytes`, `list`, `mkdir`, `remove`, `move`, `copy`, `exists` |
| `tm:db` | `open` → `Database` (`query` / `exec` / `close`) |
| `tm:data` | `vars`, `runId`, `points`, `occurrences`, `goalProgress`, `chastity`, `today` |
| `tm:agent` | `wake`, `decide` |

Anything that is not a `tm:` specifier resolves as a sandbox file
(relative specifiers against the importing file, bare names against the
sandbox root). Engine state crosses to bodies ONLY through `tm:data` —
the engine DB schemas stay private. File/DB rules (the one-engine-per-
file rule, the app-managed carve-outs) live in
[`docs/internal/data.md`](data.md).

### Run-context `vars` (`tm:data`)

A frozen snapshot computed by the engine at run start (never stored in
feature files — write session state in ordinary JS variables instead):

| Variable | Meaning |
| -------- | ------- |
| `weekday` | `sunday` … `saturday` (local time) |
| `is_weekend` | boolean |
| `hour`, `date`, `month` | local hour (0–23), day of month, month (1–12) |
| `points` | current points balance |
| `locked` | chastity lock state (boolean) |
| `streak` | consecutive successes for the run's target (exempted misses skipped) — routine/task runs |
| `best_streak` | longest such run |
| `done` | total completions of the target |
| `fails` | total failures + non-exempt lapses |
| `days_since_last` | days since the last completion (absent when `done == 0`; routines only) |

All timing is Rust-owned and honors the debug time machine in debug
builds: `wait`, audio end/marks, and engine day-rolling move together
when time is skipped.

## Widgets and the stage

`show(id, props)` mounts a widget on the session's **stage** — a
vertical **flow of self-sizing blocks**: each `show` appends a
full-width block at its content height, in creation order; `hide` /
`w.remove()` takes it back out. There are no placement props — overlay
composition (a full-bleed background behind content) is the `stack`
widget. `id` is the widget's stable address for `hide`, `w.set`, and
events. Invalid props reject the `show` call with an error naming the
widget, the type, and the bad prop.

It resolves to a **widget handle** `w`:

| Member | Meaning |
| ------ | ------- |
| `w.id` | the widget's stage id |
| `await w.done` | the widget's completion — its per-type result (below); `null` if the widget is removed first (gone is an answer, not a hang) |
| `w.state` | latest state snapshot the widget reported (sync getter) |
| `w.set(patch)` | merge a patch into the widget's props (re-validated; may reject) |
| `w.on(event, fn)` / `await w.once(event)` | widget events; `on` returns an unsubscribe, `once` resolves with the next payload (or `null` if removed) |
| `w.remove()` | remove the widget (same as `hide(w)`) |
| `w.save(name)` | voice-only: save the captured mic audio as `recordings/<name>.wav` in the sandbox — resolves with the relative path (usable in TTS via `<clip>`); rejects when nothing was recorded or headless |

Widget catalog (`props.type`, the `await w.done` result, events):

| Type | Props | `await w.done` | Events |
| ---- | ----- | -------------- | ------ |
| `text` | `text` (markdown), optional `title` | `true` when shown | — |
| `checklist` | `items: string[]`, optional `title` | `string[]` of checked labels once all are checked | `change` (checked so far) |
| `buttons` | `items: string[]`, optional `prompt` | the picked label | `pick` (the label) |
| `slider` | `min`, `max`, optional `step` (default 1), `initial` (default midpoint), `label` | never — removal (`null`) | `change` (current value) |
| `input` | `submit` (button text), optional `label`, `placeholder`, `multiline` | the submitted string | `change` (draft text) |
| `tierlist` | `tiers` (≥2 unique), `items` (≥2 unique), optional `prompt` | the placement `{tier: [items]}` once every item is placed | `change` (placement so far) |
| `timer` | `duration` (seconds), `mode` (`"down"`/`"up"`), optional `label` | `true` when a `"down"` timer hits 0; `"up"` never | `tick` (seconds remaining/elapsed) |
| `media` | slideshow config (below) | never — removal (`null`) | `tick` (slide index) |
| `beatmeter` | `bpm` + sync options (below) | never — removal (`null`) | `beat` (`{ index, accent }`) |
| `voice` | mic exercise config (below) | `{ score, passed, metrics, lines }` | `tick` (per second) |
| `lock` | `state: "locked" \| "unlocked"` | the reached state string | — |
| `stack` | `children`, optional `minH`, `gap` (below) | never — removal (`null`) | — |
| `progress` | `value` (0..1), optional `label`, `tone`, `striped` | never — removal (`null`) | — |
| `stat` | `rows: [{ label, value, hint? }]`, optional `title` | `true` on mount | — |
| `chart` | `kind: "sparkline" \| "bars"`, `data: number[]`, optional `min`, `max`, `label`, `tone` | never — removal (`null`) | — |

`progress` re-renders from `w.set({ value })`, `chart` from
`w.set({ data })` — state updates, no removal needed.

### `stack` — overlay composition

The one widget that overlays: absolutely-positioned children inside its
box, in child order (later = on top). Stack height is `max(minH`, the
tallest non-`fill` child); a stack of only `fill` children needs
`minH`. Stacks nest arbitrarily. The old full-bleed pattern is a
`"fill"` media child with content children anchored on top:

```js
show("hero", {
  type: "stack",
  minH: 320,
  children: [
    { place: "fill", widget: { type: "media", niche: "just-boobs", tags: "joi", every: "4..8" } },
    { place: "bottom", widget: { type: "beatmeter", bpm: 100, sync: s } },
    { place: { align: "end", inset: 16 }, widget: { type: "progress", value: 0.5, tone: "warn" } },
  ],
});
```

`place` is a string anchor (`"fill"`/`"center"`/`"top"`/`"bottom"`/
`"left"`/`"right"`/`"topLeft"`/`"topRight"`/`"bottomLeft"`/
`"bottomRight"` — default `"center"`) or an
`{ align, inset, pad }` object (align both axes; inset = px padding from
the stack edge; pad = px sizing shrink inside the place; each box a
number or `{ t, r, b, l }`). Children are **visual composition only**:
they get no script surface (no `w.done`, no events, no state) and a
child `id` is a key, not a stage address. Talk to widgets by showing
them at the top level.

### `media` — the slideshow

- Source form: `source` (default `redgifs`) with `niche`, `tags`,
  `block` (comma strings or arrays), `query`, `order`
  (`top`/`top7`/`top28`/`latest`/`score`/`trending`), `every` (seconds
  or a `"4..8"` range drawn fresh per slide — default `5..9` — or `bpm`,
  which folds to a fixed `60/bpm` interval; `every` and `bpm` are
  exclusive), `count` (slides per playlist, default 16, 1–40),
  `captions` (`"off"` default / `"meta"`), `effect` (comma list or
  array: `cut`/`zoom`/`pulse`/`shake`/`flash`/`grayscale`/`sepia`/
  `contrast`/`blur`/`vignette`/`scanlines`), and `lines` (authored
  caption lines, shuffled, one per slide — they win over
  `captions="meta"`).
- Direct form: `file` (sandbox-relative path or array) or `url`
  (http(s) URL or array) — exclusive, silences the source props; tempo,
  effects, and captions still apply.
- No `done` — it plays until removed; each slide switch emits `tick`
  with the new index. `show` returns as soon as the block mounts; the
  playlist resolves in the widget (loading state until it can serve).
  Identical consecutive configs reuse the running stage; `w.set` with a
  changed config fetches again; a fetch failure shows as a widget error.
  `h` sets an explicit block height in px (default: fill the frame).

The playlist resolves through the backend's on-disk playlist cache
(keyed by a hash of the config): a warm config serves instantly,
missing/stale configs download on demand and refresh stale pools in the
background.

### `beatmeter` — the metronome strip

A scrolling strip of beat marks under a fixed glowing cursor. `bpm`
(required, > 0); `pattern` — per-beat cycle of `X` (accent), `x`
(normal), `.` (rest, no click); default `"x"` (`X.x.x.x.` accents a 4/4
downbeat). `sound` — optional sandbox-relative click sample;
`volume` (default 0.5, 0–1.5), `accentGain` (multiplier on `X` beats,
default 1.5). `sync` — an `AudioHandle` (what `play` returned): clicks
and strip follow that script's nominal position (pausing with it,
re-syncing through `seek`/`loopZone`, freezing at end). Without `sync`
the meter free-runs from the moment it is shown. Every clicked beat
emits `beat` with `{ index, accent }`; no `done`.

```js
const s = await play("hypnos/edging.xml");
show("pace", { type: "beatmeter", bpm: 100, pattern: "X.x.x.x.", sync: s });
await s.mark("finale");
await hide("pace");
```

### `voice` — the live mic exercise

Live mic analysis with the six trackers, a graded score, and an
optional recording (details in `docs/internal/voice-training.md`):

- `analyzers` — subset of `pitch`, `resonance`, `intonation`, `weight`,
  `loudness`, `genderspace` (array or comma string; absent = all six).
- `minHz`/`maxHz`/`targetHz` (pitch band + target), `targetCentroid`
  (resonance, default 1500), `targetDb` (weight, default 18),
  `requiredScore` (0–1, default 0.75), `holdRatio` (0–1, default 0),
  `duration` (seconds number or `"90s"`/`"5m"` …; default 60s).
- The user starts the mic; at `duration` (or "Stop early") `await w.done`
  resolves to `{ score, passed, metrics, lines }`. A failing score only
  shows in the widget — it never fails the run; read `passed` and decide.
- `w.state.recording` mirrors the runner's forced REC dot. While
  recording, `await w.save("take1")` writes `recordings/take1.wav` and
  resolves with that sandbox-relative path.

```js
const w = await show("sample", {
  type: "voice", analyzers: ["pitch", "resonance", "intonation"],
  minHz: 180, maxHz: 280, targetHz: 220,
  requiredScore: 0.75, holdRatio: 0.6, duration: 30,
});
const r = await w.done;
if (!r.passed) await fail(`voice sample scored ${r.score.toFixed(2)}`);
const path = await w.save("sample-take");
await log("voice", "sample", `${path}\n${r.lines.join("\n")}`);
```

### `lock` — the chastity gate

`state` (required) is `"locked"` or `"unlocked"`. Already in the
required state → auto-fulfilled (`await w.done` resolves immediately
with the reached state string); otherwise the transition happens on the
stage — `locked` has the user lock with a secret code (hidden from
everyone, including you), `unlocked` releases the lock and reveals the
code on screen. Details in `docs/internal/chastity.md`.

```js
const st = await show("device", { type: "lock", state: "locked" });
await st.done; // resolves "locked" once the device is locked
```

### `tierlist` — the tier sorter

Tier rows down the left, unsorted items pooled at the bottom; the user
drags each item into a tier (or taps it, then taps where it goes).
`tiers` (≥2 unique labels, top→bottom), `items` (≥2 unique strings),
optional `prompt`. Every move mirrors into `w.state.placement` and
emits `change`; when the last item lands, `await w.done` resolves to
the placement — a `{tier: [items]}` map holding only non-empty tiers.

```js
const w = await show("rate", {
  type: "tierlist", prompt: "Sort these by how much you dread them:",
  tiers: ["S", "A", "B"], items: ["edges", "lines", "kneeling"],
});
const ranks = await w.done; // e.g. { S: ["edges"], A: ["kneeling"], B: ["lines"] }
await log("task", "tierlist", JSON.stringify(ranks));
```

## Audio — `tm:audio`

Prerendered TTS scripts (`.xml`, sandbox-relative paths; the markup is
specified in `docs/internal/tts-tags.md`):

```js
import { prepare, play } from "tm:audio";

await prepare("hypnos/warm-up.xml");          // warm the render, no sound
const s = await play("hypnos/warm-up.xml");
await s.end;                                  // resolved when playback finishes
```

| Member | Meaning |
| ------ | ------- |
| `prepare(src)` | ensure `src` is rendered and ready (no sound) |
| `play(src)` | prepare AND start → `AudioHandle`; resolves when playback actually starts (attached) or immediately on the nominal clock (headless, or attached with no mounted audio surface — such a handle stays nominal for life) |
| `s.pause()` / `s.resume()` | pause / resume |
| `s.stop()` | stop and release; `s.end` resolves like a natural end |
| `s.setVolume(v)` | master volume 0..1 (multiplies baked layer volumes) |
| `s.setSpeed(rate)` | playback rate, clamped 0.5..1.5 |
| `s.position` / `s.duration` / `s.playing` | nominal seconds elapsed / total / audible flag |
| `await s.end` | playback finished (naturally or via `stop()`); rejects on error |
| `await s.mark(name)` | resolve when the named `<mark>`/`<zone>` boundary is crossed (immediately if already crossed; `null` if playback ends first) |
| `await s.zone(name)` | same as `mark` — zones and marks share one namespace |
| `await s.timeUntil(name)` | nominal seconds from now until that boundary |
| `await s.seek(name)` | jump playback to that boundary |
| `await s.loopZone(name, n?)` | restart at the zone and play it `n` times in total (omit `n` = until `stop()`/`seek`), then continue with what follows |

Details worth knowing:

- **Positions are nominal** — the manifest's declared media seconds,
  not wall-clock, unaffected by `setSpeed`. A script with an unbounded
  part (a looped overlay) reports `Infinity`.
- **Unknown names reject** — `mark`/`zone`/`timeUntil`/`seek`/
  `loopZone` throw if the script declares no such boundary.
- **`seek`/`loopZone` restart the walk at the boundary**: everything
  after it keeps playing, everything before it (including enclosing
  background layers) is dropped. Volume and speed carry over. A
  `<random>`/`<scramble>` on the path resolves to the branch containing
  the boundary; a `<loop>` enclosing it is replayed whole.
- Handles are independent — two `play`s sound concurrently, and
  stopping the run tears them all down. While a render is running the
  session shows a progress pill for it.
- **Headless (or attached with no audio surface mounted) plays
  prerendered manifests only** on a silent nominal clock; a stale
  manifest fails with a clear message — bodies that must render fresh
  audio headlessly should `fail()` with a reason instead of hanging.

### Zones and marks — the sync seams

`<zone name="warmup">…</zone>` and `<mark name="halfway"/>` in the TTS
markup become named timeline boundaries the player notifies as playback
crosses them. Playback is pure audio — everything interactive lives in
*this* JS layer — so bracket visuals or prompts around speech with
`mark`/`zone` + `show`:

```js
const s = await play("hypnos/deepening.xml");
await s.mark("halfway");          // <mark name="halfway"/> crossed
await show("check", { type: "text", text: "Deeper now. Let go." });
await s.end;
```

## Files, databases, engine data, the agent

- **`tm:fs`** — general files under the sandbox root; reads are open,
  mutations refuse the app-managed paths (`activity.db`,
  `docs/internal/**`). Bytes cross as real `Uint8Array`s. Rules:
  [`docs/internal/data.md`](data.md).
- **`tm:db`** — SQLite on your own files; connections pin
  `journal_mode = DELETE` and die with the run even without `close()`.
  One ENGINE per file — the bash `sqlite` builtin snapshots whole files
  and will eat a concurrent engine's transactions.
- **`tm:data`** — the engine-curated reads: `points(days?)` (ledger
  series), `occurrences(container, {limit})` (a routine's history),
  `goalProgress(template, {days})` (a goal template's per-day totals),
  `chastity()` (`{ locked, lockedAt }` — the hidden code never crosses),
  `today()` (the engine's Today view: timeline, goal day-cards, open
  task instances), plus `vars` and `runId` (namespace your outputs:
  `out/${runId}.json`).
- **`tm:agent`** — `wake(message)` queues an agent turn (the same FIFO
  the `agent {message}` action feeds); `decide(req)` is a cheap
  constrained classifier (`classify`/`route`/`yesno`/`probability`)
  over the configured model, degrading to a deterministic local fallback
  marked `source: "local", confidence: 0` on any failure.

## Worked examples

Canonical examples are seeded into your sandbox under `examples/`: a
scheduled routine (`routine.js`), an on-demand routine
(`routine-tease.js`), a task template (`task.js`), goal templates
(`task-goal.js`, `task-goal-time.js`), a program (`program.js`), a
screen (`screen.js`), a store entry (`store.json`), and two TTS scripts
(`hypnos/warm-up.xml`, `hypnos/deepening.xml`) demonstrating clips,
zones, marks, tones, and overlays.
