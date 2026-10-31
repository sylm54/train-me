/*---
title: Devotion dashboard
---*/
// A SCREEN: front matter is `title` and NOTHING else — a screen has no
// scheduling, no occurrence, and no actions. The user opens it from
// Today's Screens section; the body renders fresh, NEVER resolves, and
// is torn down on navigation. Nothing is recorded engine-side. The
// shape: show widgets once, then loop — update them in place with
// `w.set` and poll engine data through tm:data for live-ish values.
import { show, wait } from "tm:ui";
import { points } from "tm:data";

const spark = await show("spark", {
  type: "chart",
  kind: "sparkline",
  label: "Points, last 14 days",
  data: [0],
});
const tally = await show("tally", {
  type: "stat",
  title: "Ledger",
  rows: [{ label: "Balance", value: 0 }],
});

while (true) {
  const { balance, series } = await points(14);
  const week = series.reduce((sum, d) => sum + d.delta, 0);
  await spark.set({ data: series.map((d) => d.delta) });
  await tally.set({
    rows: [
      { label: "Balance", value: balance },
      { label: "This week", value: `${week >= 0 ? "+" : ""}${week}` },
    ],
  });
  await wait(60); // screens never resolve — poll, paint, wait, repeat
}
