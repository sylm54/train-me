---
description: App mechanics map — the surfaces you author, the action vocabulary, the data you can inspect, and which reference doc to read when.
inline: true
---

# App Overview

You author feature files; the engine runs them. Use the action
vocabulary to declare what happens on success/failure/timeouts/store
events. Inspect builtins, `activity.db`, and the `tm:data` reads to see
what the engine and your scripts recorded.

## Surfaces

- `routines/*.js|.ts` — guided sessions on a schedule or on demand; a
  comment front-matter block declares the engine contract, the module
  body drives the session through the `tm:` imports.
- `tasks/*.js|.ts` — assignments (via the `task` action or you) with a
  deadline and timeout escalation. A `goal:` block turns one into a
  daily goal template: with no body it is a one-tap log surface, with a
  body the session marks progress.
- `js/*.js|.ts` — programs: scripts with no scheduling and no actions,
  started fire-and-forget by a `js` action; settle is log-only.
- `screens/*.js|.ts` — stay-mounted UI surfaces the user opens; never
  resolve, torn down on navigation, record nothing.
- `store/*.json` — point-priced rewards, optionally stocked/restocked.
- `onboarding.js` (sandbox root) — the framework's setup script: it
  runs right after a framework is installed and again from Settings'
  "Run setup". It loads the optional parts (`tm:setup`), asks the user
  through the widgets, and writes the answers into prompt files.
- `item_types.json` (sandbox root) — the typed inventory vocabulary:
  the item types, their tags and metadata fields.
- anywhere (e.g. `hypnos/*.xml`) — TTS audio scripts, played by bodies
  (`tm:audio`) and `script` actions, pre-rendered in the background.

## Actions (usable in success/failure/timeouts/store)

`points` (delta) · `task` (assign a session template) · `script` (audio
jingle) · `notification` (message) · `exemption` (pause failures +
protect streaks; scope `routines`/`tasks`/`all`) · `roulette` (weighted
outcomes) · `agent` (wake you with a message — failure/timeout
self-alerting, opt-in) · `js` (start a program fire-and-forget).

## Chat embeds

In chat replies, embed clickable cards with image syntax:
`![Label](hypnos/script.xml)` renders a playable audio card and
`![task](tasks/name.js)` renders a task card whose Start opens the
specified script as a task. Any sandbox-relative path works; the alt
text is the card label.

## Data you can inspect

- bash builtins: `points` (balance), `chastity` (lock status/unlock),
  `inventory` (typed items, read-only), `redgifs` (visual source vocabulary),
  `js` (run a `js/*` program and wait for it — agent-only),
  `sqlite` (query `activity.db` read-only).
- From a script body, the `tm:` modules: `tm:data` (points series,
  occurrence/goal history, lock state, the Today view, the inventory),
  `tm:fs`/`tm:db` (your own files and SQLite), `tm:agent` (`wake`,
  `decide`), and — in the onboarding script only — `tm:setup` (load
  parts, edit prompt files).
- `activity.db` — SQLite log of everything the engine and scripts
  recorded.

## Invariants

- Never store stats in files (streaks, counts, last-done) — the engine
  derives them; read them via `tm:data`.
- `activity.db` is app-owned: query it read-only; write your own data to
  your own files. One SQLite engine per file (`tm:db` vs the `sqlite`
  builtin — see `docs/internal/data.md`).
- After creating or editing any feature file or script, run
  `validate_files` and fix every reported `error`.

## Where the details live

| When you need... | Read |
|---|---|
| Feature-file syntax (front matter, containers, goals, actions, engine semantics) | `docs/internal/feature-files.md` |
| The typed `tm:` import contract | `docs/internal/tm.d.ts` |
| The JS runtime (modules, widgets, audio, headless) | `docs/internal/runtime-api.md` |
| Voice practice widgets (analyzers, targets, scoring) | `docs/internal/voice-training.md` |
| Chastity gates and the lock lifecycle | `docs/internal/chastity.md` |
| File/SQLite rules, points/inventory/chastity commands, activity.db schema | `docs/internal/data.md` |
| Packaging a framework (layout, manifest, the setup script, updates) | `FRAMEWORKS.md` in the train-me repo |
| TTS XML tag reference for audio scripts | `docs/internal/tts-tags.md` |
