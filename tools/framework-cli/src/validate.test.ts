import { expect, test } from "bun:test";
import {
  checkJsSyntax,
  jsBodyFirstLine,
  scriptSrcsInBody,
  splitJsFrontmatter,
  validateProgram,
  validateRoutine,
  validateScreen,
  validateStore,
  validateTask,
  type Diag,
} from "./validate";
import { validateOnboarding } from "./onboarding";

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

function onboardingErrors(items: unknown): string[] {
  const diags: Diag[] = [];
  validateOnboarding(items, ".", null, diags);
  return errors(diags);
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

// ── onboarding (unchanged) ─────────────────────────────────────────────────

const TIERLIST_Q = {
  id: "toys",
  answer: "tierlist",
  prompt: "Rate your toys",
  choices: ["rope", "impact", "blindfold"],
  tiers: ["S", "A", "B"],
};

test("tierlist questions validate shape", () => {
  // A well-formed tierlist lints clean, alone or with tier conditions.
  expect(onboardingErrors([{ ...TIERLIST_Q }])).toEqual([]);
  expect(
    onboardingErrors([
      { ...TIERLIST_Q },
      { kind: "text", text: "x", showIf: { id: "toys", tier: "S", includes: "rope" } },
      {
        kind: "text",
        text: "y",
        showIf: { id: "toys", tierAtLeast: "A", includes: "rope" },
      },
    ]),
  ).toEqual([]);

  // Needs tiers — at least two of them, unique and non-empty.
  expect(onboardingErrors([{ ...TIERLIST_Q, tiers: undefined }]).join("\n")).toContain(
    "at least 2 `tiers`",
  );
  expect(onboardingErrors([{ ...TIERLIST_Q, tiers: ["S", "S"] }]).join("\n")).toContain(
    "must be non-empty and unique",
  );
  // Items must be unique too, and at least two of them.
  expect(
    onboardingErrors([{ ...TIERLIST_Q, choices: ["rope", "rope"] }]).join("\n"),
  ).toContain("must be non-empty and unique");
  expect(
    onboardingErrors([{ ...TIERLIST_Q, choices: ["rope"] }]).join("\n"),
  ).toContain("at least 2 `choices`");
});

test("tier showIf scopes must name a tierlist question above and its tier", () => {
  // Unknown tier name.
  expect(
    onboardingErrors([
      { ...TIERLIST_Q },
      { kind: "text", text: "x", showIf: { id: "toys", tier: "Z", includes: "rope" } },
    ]).join("\n"),
  ).toContain("does not define");
  // Scoping a non-tierlist question.
  expect(
    onboardingErrors([
      { id: "n", answer: "open", prompt: "p" },
      { kind: "text", text: "x", showIf: { id: "n", tier: "S", includes: "rope" } },
    ]).join("\n"),
  ).toContain("is not a tierlist question above it");
  // Scoping a question BELOW (self-reference included) is rejected.
  expect(
    onboardingErrors([
      {
        id: "t2",
        answer: "tierlist",
        prompt: "p",
        choices: ["a", "b"],
        tiers: ["S", "A"],
        showIf: { id: "t2", tier: "S", includes: "a" },
      },
    ]).join("\n"),
  ).toContain("is not a tierlist question above it");
  // Combining both scopes.
  expect(
    onboardingErrors([
      { ...TIERLIST_Q },
      {
        kind: "text",
        text: "x",
        showIf: { id: "toys", tier: "S", tierAtLeast: "A", includes: "rope" },
      },
    ]).join("\n"),
  ).toContain("cannot combine");
  // A tier scope without a comparator.
  expect(
    onboardingErrors([
      { ...TIERLIST_Q },
      { kind: "text", text: "x", showIf: { id: "toys", tier: "S" } },
    ]).join("\n"),
  ).toContain("needs at least one of");
});
