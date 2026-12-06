/*---
title: Set up your training
---*/
// THE ONBOARDING SCRIPT. A framework ships it as
// `base/agent_files/onboarding.js`. It starts right after the framework's
// base is installed and does the rest of the setup itself — one script,
// with the widgets every script has:
//
//   1. which optional parts to load        tm:setup `load` / `unload`
//   2. the user's profile and preferences  the question widgets
//   3. what they own                       the `items` widget
//   4. the answers, where the agent reads them
//                                          tm:setup `*Prompt` + tm:fs
//
// Front matter is `title` and NOTHING else — like a screen: no schedule,
// no occurrence, no actions. The body resolving ends the setup; throwing
// (or `fail(reason)`) ends it with the reason shown. Nothing is rolled
// back: what was written stays, and Settings → "Run setup" starts this
// again — `loaded()` then reports the parts an earlier run installed, so
// the same script can change a selection.
import { show, hide, log } from "tm:ui";
import { writeText, importFile } from "tm:fs";
import { itemTypes } from "tm:data";
import {
  framework,
  parts,
  loaded,
  load,
  unload,
  listPrompts,
  readPrompt,
  writePrompt,
  editPrompt,
} from "tm:setup";

await show("intro", {
  type: "text",
  title: framework.name,
  text: `Setting up **${framework.name}** ${framework.version} — a few questions, then your training is configured.`,
});

// ── 1. Parts ────────────────────────────────────────────────────────────────
// A part is any folder of the framework package besides `base/`, with the
// same `prompts/` + `agent_files/` layout. Only the base is installed
// until `load` merges one in; loads are recorded, so a framework update
// re-applies them.
const available = await parts();

if (available.includes("journal")) {
  const was = (await loaded()).some((p) => p.part === "journal");
  const pick = await show("journal", {
    type: "buttons",
    prompt: "Keep a training journal?",
    hint: "A daily check-in routine, plus a journal file the agent reads.",
    items: ["Yes", "No"],
  });
  const yes = (await pick.done) === "Yes";
  if (yes && !was) await load("journal");
  // Unloading restores what the part covered (base, or a part loaded
  // later) and deletes what nothing else provides. It errors for a part
  // that is not loaded — hence the check.
  if (!yes && was) await unload("journal");
  await hide(pick);
}

// A filter loads a SLICE of a part — a destination-relative glob — so one
// part can hold a lot without being split into many. `rules/*.md` takes
// those files wherever they land (prompt store or sandbox alike); a
// `prompts/…` glob names the prompt store only. Loading a part whole
// covers its earlier filtered loads; `unload(part)` takes every load of
// it back out — the idiom for a choice that changes between runs.
if (available.includes("training")) {
  const depth = await show("depth", {
    type: "buttons",
    prompt: "How thorough should the training module be?",
    items: ["Full", "The core rules only"],
    note: "Anything about your limits I should write down?",
  });
  // With a `note` box the answer waits for Continue, and the value is
  // `{ answer, note }` rather than the bare answer.
  const { answer, note } = await depth.done;
  if ((await loaded()).some((p) => p.part === "training")) await unload("training");
  await load("training", answer === "Full" ? undefined : "prompts/rules/core-*.md");
  if (note) await writeText("LIMITS.md", `${note.trim()}\n`);
  await hide(depth);
}

// ── 2. The user ─────────────────────────────────────────────────────────────
// Every question widget takes `prompt`, `hint`, `skip` (a Skip button —
// `done` resolves `null`) and `note` (the notes box above).
const exp = await show("experience", {
  type: "rating",
  prompt: "How experienced are you?",
  min: 1,
  max: 5,
  minLabel: "brand new",
  maxLabel: "very",
});
const experience = await exp.done; // e.g. 3 — a rating completes on the pick

const focus = await show("focus", {
  type: "ranking",
  prompt: "What should training focus on? Most important first:",
  items: ["obedience", "voice", "fitness", "service"],
});
const focuses = await focus.done; // e.g. ["voice", "obedience", "fitness", "service"]

const schedule = await show("schedule", {
  type: "boolgrid",
  prompt: "When can you train? Tick every box that works.",
  rows: ["weekdays", "weekends"],
  cols: ["morning", "afternoon", "night"],
  rowLabel: "Day",
  colLabel: "Time",
});
const slots = await schedule.done; // e.g. { weekdays: ["night"], weekends: ["morning", "afternoon"] }

// The tier grid has two tier axes: every item goes into exactly one cell.
const dread = await show("dread", {
  type: "tiergrid",
  prompt: "Sort each task: how much you dread it, and whether you can do it discreetly.",
  rows: ["dread", "fine with"],
  cols: ["discreet", "not discreet"],
  rowLabel: "Feeling",
  colLabel: "Discretion",
  items: ["lines", "kneeling", "edges"],
});
const sorted = await dread.done; // e.g. { dread: { discreet: ["kneeling"] }, "fine with": { "not discreet": ["lines", "edges"] } }

// ── 3. What they own ────────────────────────────────────────────────────────
// The `items` widget is the inventory editor. It opens on everything
// stored plus the `initial` drafts; the user edits and saves in one
// transaction, and `done` is the inventory as it stands (`null` = Skip,
// nothing written). The types on offer are the framework's, from
// `item_types.json` — see `examples/item_types.json`.
const typeNames = (await itemTypes())
  .filter((t) => t.id !== "other")
  .map((t) => t.name);

const backup = await show("backup", {
  type: "buttons",
  prompt: "Do you have an inventory backup to restore?",
  items: ["No, start from scratch", "Yes — let me pick the file"],
});
let drafts = [];
if ((await backup.done) === "Yes — let me pick the file") {
  // The app's open dialog; `null` when the user cancels.
  const file = await importFile({ filters: [{ name: "Inventory backup", extensions: ["json"] }] });
  if (file?.text) {
    try {
      drafts = JSON.parse(file.text).items ?? [];
    } catch {
      // Not a backup after all — start empty.
    }
  }
}
await hide(backup);

const gearProps = {
  type: "items",
  prompt: "List what you own. Add each item, pick its type, fill in its details:",
  initial: drafts,
  allowEmpty: false,
};
if (typeNames.length > 0) gearProps.hint = `Types: ${typeNames.join(", ")}`;
const gear = await show("gear", gearProps);
const inventory = await gear.done; // e.g. [{ id: 1, name: "Silicone plug", type: "plug", … }]
await hide(gear);

// ── 4. Write it where the agent reads it ────────────────────────────────────
// Prompt files are the system prompt's own material (`<app_data>/prompts/`):
// `main_agent.md` renders `{{embed 'profile.md'}}` and the profile is part
// of the agent's instructions. `tm:setup` writes those. Sandbox files —
// what the agent reads AND writes with its tools, pulled into a prompt by
// `{{include './JOURNAL.md'}}` — still go through `tm:fs`.
const lines = [
  "# User profile",
  "",
  "Filled in by the framework's setup script — re-run it from Settings to change.",
  "",
  `- **Experience:** ${experience} of 5`,
  `- **Focuses, most important first:** ${focuses.join(", ")}`,
  `- **Training slots:** ${Object.entries(slots)
    .map(([day, times]) => `${day}: ${times.join(", ")}`)
    .join("; ")}`,
  "- **Tasks:**",
  ...Object.entries(sorted).flatMap(([feeling, cols]) =>
    Object.entries(cols).map(([place, items]) => `  - ${items.join(", ")} — ${feeling}, ${place}`),
  ),
  `- **Gear:** ${inventory.map((i) => i.name).join(", ") || "none listed"}`,
];
await writePrompt("profile.md", `${lines.join("\n")}\n`);

// A shipped prompt can leave a token for the setup to fill. `oldString`
// must occur exactly once unless `{ all: true }`; a missing one is an
// error, so check first (reading a prompt that does not exist is an
// error too — `listPrompts` tells what the framework ships).
const NICK = "__NICKNAME__";
const promptFiles = (await listPrompts()).map((entry) => entry.path);
if (promptFiles.includes("main_agent.md") && (await readPrompt("main_agent.md")).includes(NICK)) {
  const nick = await show("nick", {
    type: "input",
    prompt: "What should the agent call you?",
    submit: "That's me",
    placeholder: "Nickname",
  });
  await editPrompt("main_agent.md", NICK, (await nick.done).trim() || "trainee", { all: true });
  await hide(nick);
}

await log(
  "onboarding",
  "done",
  `${framework.name} ${framework.version}: parts [${(await loaded())
    .map((p) => p.part)
    .join(", ")}], ${inventory.length} item(s)`,
);
// Resolving ends the setup.
