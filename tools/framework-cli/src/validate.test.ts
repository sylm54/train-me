import { expect, test } from "bun:test";
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "fs";
import { tmpdir } from "os";
import { dirname, join } from "path";
import { lint } from "./lint";
import {
  checkJsSyntax,
  jsBodyFirstLine,
  scriptSrcsInBody,
  splitJsFrontmatter,
  validateItemTypes,
  validateOnboardingScript,
  validateProgram,
  validateRoutine,
  validateScreen,
  validateStore,
  validateTask,
  type Diag,
} from "./validate";

const errors = (d: Diag[]) => d.filter((x) => x.severity === "error").map((x) => x.message);
const warnings = (d: Diag[]) => d.filter((x) => x.severity === "warning").map((x) => x.message);

function routineDiags(content: string): Diag[] {
  const diags: Diag[] = [];
  validateRoutine(content, diags);
  return diags;
}

/** A routine with the given front-matter lines and a valid body. */
function routine(fm: string, body = "await wait(1);"): string {
  return `/*---\n${fm}\n---*/\n${body}`;
}

// ── comment front-matter ───────────────────────────────────────────────────

test("comment front-matter splits verbatim body", () => {
  const content = "/*---\ntitle: T\n---*/\nawait wait(1);\nawait wait(2);";
  const split = splitJsFrontmatter(content);
  expect(split.kind).toBe("block");
  if (split.kind !== "block") return;
  expect(split.fm).toBe("title: T\n");
  expect(split.body).toBe("await wait(1);\nawait wait(2);");
  expect(jsBodyFirstLine(split.fm)).toBe(4);
});

test("missing or unterminated front-matter is an error", () => {
  expect(errors(routineDiags("await wait(1);")).join("\n")).toContain(
    "the first line must be exactly `/*---`",
  );
  expect(errors(routineDiags("/*---\ntitle: T\nawait wait(1);")).join("\n")).toContain(
    "never closed",
  );
  // No leading-whitespace tolerance: ` /*---` does not open the block.
  expect(errors(routineDiags(" /*---\ntitle: T\n---*/\nawait wait(1);")).length).toBe(1);
});

test("leftover format key warns, valid routine parses clean", () => {
  const d = routineDiags(routine("title: T\nschedule: 0 8 * * *\ntimeframe: 45m"));
  expect(errors(d)).toEqual([]);
  expect(warnings(d)).toEqual([]);

  const withFormat = routineDiags(routine("format: 2\ntitle: T"));
  expect(errors(withFormat)).toEqual([]);
  expect(warnings(withFormat).join("\n")).toContain("`format:` no longer exists");
});

// ── JS body syntax (module goal, never executed) ───────────────────────────

test("valid module bodies parse and invalid ones are rejected", () => {
  const ok = routineDiags(
    routine("title: T", 'import { play } from "tm:audio";\nconst s = await play("hypnos/a.xml");\nawait s.end;'),
  );
  expect(errors(ok)).toEqual([]);

  const bad = routineDiags(routine("title: T", "await wait(1);\nconst x = {;"));
  const es = errors(bad);
  expect(es.length).toBe(1);
  expect(es[0]).toContain("invalid JavaScript");
});

test("module syntax is legal (bodies are ES modules); a top-level return is not", () => {
  expect(errors(routineDiags(routine("title: T", 'import { x } from "y";')))).toEqual([]);
  expect(errors(routineDiags(routine("title: T", "export const a = 1;")))).toEqual([]);
  const diags: Diag[] = [];
  checkJsSyntax("await wait(30);\nreturn;", 1, diags);
  expect(errors(diags).join("\n")).toContain("module");
});

// ── quoted .xml discovery over JS bodies ───────────────────────────────────

test("script discovery scans quoted .xml strings in the body", () => {
  const content = routine(
    "title: T",
    [
      'const a = await play("hypnos/warm.xml");',
      "const b = await play('hypnos/other.xml');",
      'const not1 = "readme.md";      // not .xml',
      'const not2 = "x.xml.txt";      // does not end in .xml',
      'const not3 = "http://x/y.xml"; // kept — resolution filters later',
      "const mixed = \"a.xml';         // unterminated → no match",
    ].join("\n"),
  );
  const diags: Diag[] = [];
  const parsed = validateRoutine(content, diags);
  expect(parsed?.scripts.sort()).toEqual([
    "http://x/y.xml",
    "hypnos/other.xml",
    "hypnos/warm.xml",
  ]);
});

// ── actions / keys ──────────────────────────────────────────────────────────

test("agent action validates its message", () => {
  const withFailure = (failure: string): Diag[] =>
    routineDiags(routine(`title: T\nschedule: 0 8 * * *\n${failure}`));
  expect(errors(withFailure('failure: { "type": "agent", "message": "check in" }'))).toEqual([]);
  expect(errors(withFailure('failure: { "type": "agent" }')).join("\n")).toContain(
    "`message` is required",
  );
  expect(errors(withFailure('failure: { "type": "agent", "message": "   " }')).join("\n")).toContain(
    "`message` is required",
  );
});

test("js action requires a js/ program path and collects the reference", () => {
  const withAction = (action: string): Diag[] =>
    routineDiags(routine(`title: T\nschedule: 0 8 * * *\n${action}`));
  expect(
    errors(withAction('success: { "type": "js", "src": "js/digest.js" }')),
  ).toEqual([]);
  expect(
    errors(withAction('success: { "type": "js", "src": "tasks/oops.js" }')).join("\n"),
  ).toContain("program path");
  expect(
    errors(withAction('success: { "type": "js", "src": "js/../tasks/oops.js" }')).join("\n"),
  ).toContain("program path");
  const withRef: Diag[] = [];
  const p = validateRoutine(
    `/*---\ntitle: T\nsuccess: { "type": "js", "src": "js/digest.ts" }\n---*/\nvoid 0;`,
    withRef,
  );
  expect(p?.programs).toEqual(["js/digest.ts"]);
});

test("exemption scope: habits is gone, tasks covers goal templates", () => {
  const withFailure = (failure: string): Diag[] =>
    routineDiags(routine(`title: T\nschedule: 0 8 * * *\n${failure}`));
  expect(
    errors(withFailure('failure: { "type": "exemption", "duration": "24h", "scope": "tasks" }')),
  ).toEqual([]);
  expect(
    errors(withFailure('failure: { "type": "exemption", "duration": "24h", "scope": "habits" }')).join("\n"),
  ).toContain("habits no longer exists");
  expect(
    errors(withFailure('failure: { "type": "exemption", "duration": "24h", "scope": "routines" }')),
  ).toEqual([]);
  expect(
    errors(withFailure('failure: { "type": "exemption", "duration": "24h", "scope": "nope" }')).join("\n"),
  ).toContain("must be routines, tasks, or all");
});

test("task containers validate timeouts and template refs", () => {
  const content = `/*---
title: Check
timeframe: 2h
timeouts: [{ "after": "30m", "action": { "type": "task", "template": "extra" } }]
success: { "type": "points", "delta": 10 }
---*/
import { show } from "tm:ui";
await show("t", { type: "text", text: "Check the device." });`;
  const diags: Diag[] = [];
  const parsed = validateTask(content, diags);
  expect(errors(diags)).toEqual([]);
  expect(parsed?.templates).toEqual(["extra"]);
  expect(parsed?.hasGoal).toBe(false);
});

test("goal grammar: min/max, count/minutes mutual exclusion, every=day", () => {
  const taskWith = (fm: string): Diag[] => {
    const diags: Diag[] = [];
    validateTask(`/*---\n${fm}\n---*/\nvoid 0;`, diags);
    return diags;
  };
  expect(errors(taskWith("title: T\ngoal:\n  every: day\n  type: min\n  count: 3"))).toEqual([]);
  expect(errors(taskWith("title: T\ngoal:\n  type: min\n  minutes: 40"))).toEqual([]);
  expect(
    errors(taskWith("title: T\ngoal:\n  every: week\n  type: min\n  count: 3")).join("\n"),
  ).toContain("`every` must be `day`");
  expect(
    errors(taskWith("title: T\ngoal:\n  type: min\n  count: 2\n  minutes: 40")).join("\n"),
  ).toContain("mutually exclusive");
  expect(
    errors(taskWith("title: T\ngoal:\n  type: sideways\n  count: 2")).join("\n"),
  ).toContain("`type` is required");
  expect(errors(taskWith("title: T\ngoal:\n  type: min")).join("\n")).toContain(
    "`count` or `minutes`",
  );
  // A goal marks the parsed template.
  const diags: Diag[] = [];
  const parsed = validateTask(
    "/*---\ntitle: T\ngoal:\n  every: day\n  type: max\n  count: 0\n---*/",
    diags,
  );
  expect(parsed?.hasGoal).toBe(true);
});

test("programs are title-only; the routine grammar on one is an error", () => {
  const programWith = (fm: string): Diag[] => {
    const diags: Diag[] = [];
    validateProgram(`/*---\n${fm}\n---*/\nvoid 0;`, diags);
    return diags;
  };
  expect(errors(programWith("title: Nightly digest"))).toEqual([]);
  expect(
    errors(programWith("title: T\nschedule: 0 8 * * *")).join("\n"),
  ).toContain("does not exist on programs");
  expect(
    errors(programWith("title: T\nsuccess: { \"type\": \"points\", \"delta\": 1 }")).join("\n"),
  ).toContain("does not exist on programs");
});

test("screens are title-only; any other key is an error", () => {
  const screenWith = (fm: string): Diag[] => {
    const diags: Diag[] = [];
    validateScreen(`/*---\n${fm}\n---*/\nfor (;;) { await wait(60); }`, diags);
    return diags;
  };
  expect(errors(screenWith("title: Dashboard"))).toEqual([]);
  expect(
    errors(screenWith("title: T\nschedule: 0 8 * * *")).join("\n"),
  ).toContain("does not exist on screens");
  expect(
    errors(screenWith("title: T\ndescription: x")).join("\n"),
  ).toContain("`title` and nothing else");
});

test("store entries still validate", () => {
  const diags: Diag[] = [];
  validateStore(
    JSON.stringify({ title: "Pass", price: 5, action: { type: "points", delta: 0 } }),
    diags,
  );
  expect(errors(diags)).toEqual([]);
  const bad: Diag[] = [];
  validateStore(JSON.stringify({ title: "No price" }), bad);
  expect(errors(bad).join("\n")).toContain("`price` is required");
});

// ── the onboarding script (base/agent_files/onboarding.js) ──────────────────

function setupDiags(body: string, fm = "title: Set up"): Diag[] {
  const diags: Diag[] = [];
  validateOnboardingScript(`/*---\n${fm}\n---*/\n${body}`, diags);
  return diags;
}

test("the onboarding script is title-only like a screen, with a module body", () => {
  expect(
    errors(
      setupDiags(
        [
          'import { load } from "tm:setup";',
          'import { show } from "tm:ui";',
          'const w = await show("p", { type: "buttons", items: ["a"] });',
          'if ((await w.done) === "a") await load("journal");',
        ].join("\n"),
      ),
    ),
  ).toEqual([]);
  // The routine grammar on it is an error, and so is any key but `title`.
  expect(
    errors(setupDiags("void 0;", "title: T\nschedule: daily")).join("\n"),
  ).toContain("does not exist on onboarding scripts");
  expect(
    errors(setupDiags("void 0;", "title: T\ndescription: x")).join("\n"),
  ).toContain("`title` and nothing else");
  expect(errors(setupDiags("void 0;", "schedule: daily")).join("\n")).toContain(
    "onboarding script: `title` is required",
  );
  const bare: Diag[] = [];
  validateOnboardingScript("void 0;", bare);
  expect(errors(bare).join("\n")).toContain("onboarding script has no front-matter");
  // An empty body with a valid block is not an error (the grammar is what
  // is checked here).
  expect(errors(setupDiags(""))).toEqual([]);
  expect(errors(setupDiags("const x = {;")).join("\n")).toContain("invalid JavaScript");
});

// ── item types (base/agent_files/item_types.json) ───────────────────────────

function typeErrors(json: unknown): string[] {
  const diags: Diag[] = [];
  validateItemTypes(json, diags);
  return errors(diags);
}

const TOY = {
  id: "toy",
  name: "Toy",
  tags: ["quiet", "loud"],
  metadata: [
    { id: "size", label: "Size", type: "number", unit: "cm", min: 0 },
    { id: "color", type: "string" },
    { id: "favorite", type: "bool", default: false },
  ],
};

test("item types validate shape, fields and parent links", () => {
  // A type with a child that inherits from it; a bare array works too.
  expect(
    typeErrors({ types: [TOY, { id: "plug", parent: "toy", tags: ["insertable"] }] }),
  ).toEqual([]);
  expect(typeErrors([TOY])).toEqual([]);

  expect(typeErrors({}).join("\n")).toContain("expected a `types` array");
  expect(typeErrors({ types: "nope" }).join("\n")).toContain("`types` must be an array");
  expect(typeErrors("nope").join("\n")).toContain("expected an object with a `types` array");

  // Ids: present, unique, and `other` is reserved.
  expect(typeErrors({ types: [{ name: "No id" }] }).join("\n")).toContain("type #1 has no `id`");
  expect(typeErrors({ types: [{ id: "other" }] }).join("\n")).toContain("`other` is implicit");
  expect(typeErrors({ types: [TOY, { id: "toy" }] }).join("\n")).toContain(
    "type `toy` is declared twice",
  );
  expect(typeErrors({ types: [{ id: "a", tags: "quiet" }] }).join("\n")).toContain(
    "`tags` must be an array of strings",
  );

  // Fields: an unknown kind, a duplicate, a bad default, an inverted range.
  expect(
    typeErrors({ types: [{ id: "a", metadata: [{ id: "x", type: "colour" }] }] }).join("\n"),
  ).toContain("`type` must be number, string or bool");
  expect(
    typeErrors({
      types: [{ id: "a", metadata: [{ id: "x", type: "number" }, { id: "x", type: "number" }] }],
    }).join("\n"),
  ).toContain("metadata field `x` of type `a` is declared twice");
  expect(
    typeErrors({ types: [{ id: "a", metadata: [{ id: "x", type: "number", default: "big" }] }] })
      .join("\n"),
  ).toContain("is not a number");
  expect(
    typeErrors({ types: [{ id: "a", metadata: [{ id: "x", type: "number", min: 5, max: 1 }] }] })
      .join("\n"),
  ).toContain("min 5 is above max 1");
  // … while a numeric string reads as a number default, and `yes` as a bool.
  expect(
    typeErrors({
      types: [
        {
          id: "a",
          metadata: [
            { id: "x", type: "number", default: "8" },
            { id: "y", type: "bool", default: "yes" },
          ],
        },
      ],
    }),
  ).toEqual([]);

  // Parents: an unknown one, itself, a cycle.
  expect(typeErrors({ types: [{ id: "a", parent: "ghost" }] }).join("\n")).toContain(
    "parent `ghost` is not a type",
  );
  expect(typeErrors({ types: [{ id: "a", parent: "a" }] }).join("\n")).toContain(
    "type `a` is its own parent",
  );
  expect(
    typeErrors({ types: [{ id: "a", parent: "b" }, { id: "b", parent: "a" }] }).join("\n"),
  ).toContain("forms a cycle");
});

// ── lint, end to end ────────────────────────────────────────────────────────

/** A throwaway framework from `{ relative path: contents }`; returns its root. */
function framework(files: Record<string, string>): string {
  const dir = mkdtempSync(join(tmpdir(), "tm-fw-"));
  for (const [rel, content] of Object.entries(files)) {
    const path = join(dir, rel);
    mkdirSync(dirname(path), { recursive: true });
    writeFileSync(path, content);
  }
  return dir;
}

/** `lint`'s verdict on `dir` as one string (its logging is captured, not printed). */
function lintOutput(dir: string): { code: number; output: string } {
  const lines: string[] = [];
  const orig = { log: console.log, error: console.error };
  console.log = (...a: unknown[]) => {
    lines.push(a.join(" "));
  };
  console.error = (...a: unknown[]) => {
    lines.push(a.join(" "));
  };
  try {
    return { code: lint(dir), output: lines.join("\n") };
  } finally {
    console.log = orig.log;
    console.error = orig.error;
    rmSync(dir, { recursive: true, force: true });
  }
}

const MANIFEST = JSON.stringify({ id: "fw", name: "FW", description: "d", version: "1.0.0" });
const SETUP = [
  "/*---",
  "title: Set up",
  "---*/",
  'import { show } from "tm:ui";',
  'import { loaded, load, unload, writePrompt } from "tm:setup";',
  'const was = (await loaded()).some((p) => p.part === "journal");',
  'const pick = await show("j", { type: "buttons", prompt: "Journal?", items: ["Yes", "No"] });',
  'if ((await pick.done) === "Yes" && !was) await load("journal");',
  'await writePrompt("profile.md", "# Profile\n");',
].join("\n");

test("lint: the setup script, the prompts it generates, item types and parts", () => {
  // The documented shape lints clean: a base whose prompt embeds a file the
  // setup script generates, an item-type vocabulary, a part the script loads.
  const ok = lintOutput(
    framework({
      "manifest.json": MANIFEST,
      "base/prompts/main_agent.md": "# Agent\n{{embed 'profile.md'}}\n{{include './USER.md'}}",
      "base/agent_files/onboarding.js": SETUP,
      "base/agent_files/item_types.json": JSON.stringify({ types: [TOY] }),
      "journal/agent_files/JOURNAL.md": "journal",
    }),
  );
  expect(ok.code).toBe(0);

  // A target nobody ships and nothing writes is still an error.
  const dangling = lintOutput(
    framework({
      "manifest.json": MANIFEST,
      "base/prompts/main_agent.md": "{{embed 'gone.md'}}\n{{include './gone-too.md'}}",
    }),
  );
  expect(dangling.code).toBe(1);
  expect(dangling.output).toContain("embed not found (prompt store): gone.md");
  expect(dangling.output).toContain("include not found (agent_files): ./gone-too.md");

  // The pre-script setup files are refused, as the app refuses them.
  const legacy = lintOutput(
    framework({ "manifest.json": MANIFEST, "config.json": "{}", "base/prompts/a.md": "x" }),
  );
  expect(legacy.code).toBe(1);
  expect(legacy.output).toContain("older app version");

  // The script follows the screen grammar. A part it names that the package
  // does not ship is a WARNING (the call may be guarded by `parts()`; the
  // app's run-time error lists what exists) — one per part, however many
  // `load`/`unload` calls name it.
  const missing = lintOutput(
    framework({
      "manifest.json": MANIFEST,
      "base/agent_files/onboarding.js": SETUP.replaceAll("journal", "diary"),
      "base/prompts/a.md": "x",
    }),
  );
  expect(missing.code).toBe(0);
  expect(missing.output).toContain("base/agent_files/onboarding.js");
  expect(missing.output.match(/is not a part folder/g)?.length).toBe(1);
  expect(missing.output).toContain("`diary`");

  const scheduled = lintOutput(
    framework({
      "manifest.json": MANIFEST,
      "base/agent_files/onboarding.js": "/*---\ntitle: T\nschedule: daily\n---*/\nvoid 0;",
    }),
  );
  expect(scheduled.code).toBe(1);
  expect(scheduled.output).toContain("does not exist on onboarding scripts");

  // A folder that is not a part (no prompts/, no agent_files/) is not linted
  // as one — and a broken vocabulary is an error.
  const types = lintOutput(
    framework({
      "manifest.json": MANIFEST,
      "notes/README.txt": "not a part",
      "base/agent_files/item_types.json": JSON.stringify({ types: [{ id: "other" }] }),
    }),
  );
  expect(types.code).toBe(1);
  expect(types.output).toContain("base/agent_files/item_types.json");
  expect(types.output).toContain("`other` is implicit");
});
