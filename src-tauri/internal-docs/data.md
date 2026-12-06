---
description: Agent data access, the `points` and `inventory` bash builtins, chastity commands, the `js` program runner, the activity.db SQLite schema, and the file/SQLite rules every engine shares.
---

# Data & Builtins

## Points (`points` bash builtin)

- `points info` shows balance + recent entries.
- `points grant <n> "reason"` / `points deduct <n> "reason"` append visible, reasoned deltas. Negative balances are just a number.

## Inventory (`inventory` bash builtin)

- `inventory items` / `inventory items <id>` — every owned item / one item.
- `inventory types` / `inventory types <id>` — the item types the framework
  declares / one of them.
- **Read-only.** Items are the user's: they add, change and remove them —
  through the `items` widget a script shows, or the Inventory tab. The
  agent only reads.
- An item is a `name`, a `description`, a `type`, the `tags` of that type
  it carries, and a `meta` value per metadata field of the type. The types
  come from the framework's `item_types.json` (sandbox root): each declares
  its tags, its metadata fields (`number`, `string` or `bool`, with an
  optional unit, range, default and `required`), and optionally a `parent`
  type it inherits both from. `other` always exists and is free-form — any
  tags, any key/value `meta`.
- From a script body: `items()` and `itemTypes()` from `tm:data`.

## Chastity (`chastity` bash builtin)

- `chastity info` — current lock status. `chastity unlock` — unlocks headless (the hidden code stays hidden). See `docs/internal/chastity.md` for the gate lifecycle.

## Programs (`js` bash builtin)

- `js js/<name>.js [timeout_secs]` — run a program in the app's script
  runtime and wait for it to settle: exit 0 on success, the failure
  reason on exit 1, exit 124 on timeout (default 600s, max 3600s — the
  run is torn down).
- Programs are agent-only (the user never sees them) and block other
  bash commands while running — keep them short. No scheduling, no
  success/failure actions; see `docs/internal/feature-files.md`.

## Activity log (`activity.db` SQLite)

- Query it read-only via the `sqlite` builtin. Schema:

```sql
CREATE TABLE IF NOT EXISTS activity (
    id       INTEGER PRIMARY KEY AUTOINCREMENT,
    ts       TEXT    NOT NULL,
    feature  TEXT    NOT NULL,
    action   TEXT    NOT NULL,
    details  TEXT    NOT NULL DEFAULT ''
);
```

- `ts` is RFC 3339. The engine logs routine/goal/task/store events; session runs log failures under `session`; scripts append via `log(feature, action, details)` with whatever feature names the body chooses.
- **`activity.db` is app-owned.** It is the user-visible event stream, written by the app's own engine. `tm:fs` refuses to modify it (or its journal sidecars) and `tm:db` refuses non-readonly opens of it — query it readonly; agent-collected data lives in its own files.

## SQLite rule: one engine per file

Three SQLite engines can touch files under this sandbox, and they do not
interoperate on disk:

- **rusqlite** — the app's engine (`tm:db`, and the app's own stores).
- **Turso** (the `sqlite` bash builtin) — loads the whole DB file per
  invocation and writes it back (a whole-file snapshot).
- **raw byte writes** (`tm:fs.writeBytes`) — bypass journaling entirely.

A WAL-mode file written by one engine loses committed transactions when
Turso snapshots only the main file. Therefore:

- **Every DB file is opened by exactly one engine at a time.** Never query
  a file with the bash `sqlite` builtin while a `tm:db` connection to it
  is open; never `writeBytes` into a live DB file.
- `tm:db` pins `journal_mode = DELETE` (the rollback-journal default) on
  every writable open, so a Turso snapshot-restore round-trip and a
  rusqlite connection agree on the on-disk image. Within one run, share a
  single `Database` handle instead of opening the same file twice.
- `tm:db` connections close when the run ends even if the script never
  calls `close()`.

## App-managed paths (enforced)

Two things under this sandbox survive arbitrary bodies — the event stream
and the app's own docs (including `docs/internal/tm.d.ts`, the typed
reference of the `tm:` module imports):

- `activity.db` (+ `activity.db-*` sidecars) — mutations via `tm:fs` and
  non-readonly opens via `tm:db` are **rejected**, not warned.
- `docs/internal/**` — mutations via `tm:fs` are rejected; `tm:db` may
  not open anything there at all.

Everything else under this sandbox is one trust level: the bash sandbox
already grants read-write over it, so `tm:fs` adds no new power. The
carve-outs above are defense-in-depth for the files the *app* needs, not
a sandbox boundary.
