/*---
title: Nightly ledger digest
---*/
// A PROGRAM: front matter is `title` and nothing else — programs have
// no scheduling and no actions. One runs when a `{ "type": "js", "src":
// "js/program.js" }` action fires, fire-and-forget: the run starts in
// the background and settling is log-only (activity feature `program`),
// so programs never award or deduct points themselves. Use them for
// automation that isn't a session: checks, generators, file reports —
// like this digest of engine-curated data.
import { writeText } from "tm:fs";
import { log, notify } from "tm:ui";
import { points, goalProgress, runId } from "tm:data";

const { balance, series } = await points(7);
const week = series.reduce((sum, d) => sum + d.delta, 0);

// Per-day totals of a goal template — a tasks/<name>.js file with a
// `goal:` block. Replace "cold-shower" with one of your own.
const goals = await goalProgress("cold-shower", { days: 7 });
const hit = goals.filter((d) => d.status === "success").length;

const report = {
  runId,
  balance,
  weekDelta: week,
  goal: { template: "cold-shower", daysHit: hit, of: goals.length },
};

// One-shot outputs are namespaced by the run id, so re-runs never
// overwrite each other.
await writeText(`out/${runId}.json`, JSON.stringify(report, null, 2));
await notify(
  `Ledger digest: ${week >= 0 ? "+" : ""}${week} pts this week; ` +
    `goal hit ${hit}/${goals.length} days.`,
);
await log("program", "digest", report);
