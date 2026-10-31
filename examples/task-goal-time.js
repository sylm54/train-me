/*---
title: Voice practice
goal:
  every: day
  type: min
  minutes: 40
success: { "type": "points", "delta": 10 }
failure: { "type": "points", "delta": -5 }
---*/
// A minutes goal WITH a session body: the do-surface is orthogonal to the
// accounting. Today offers a minutes prompt (log an amount toward the
// daily goal) and a Start button — completing this session adds its
// elapsed run minutes (resolved − started, clamped to one day's worth)
// to the same daily total. Either surface just marks progress; the
// engine owns the accounting.
import { show, log, wait } from "tm:ui";

await show("intro", {
  type: "text",
  text: "Practice session — 25 minutes of scales and reads.",
});
await wait(25 * 60); // wait() takes plain seconds (front-matter-style "25m" is not valid here)
await log("practice", "session", { minutes: 25 });
