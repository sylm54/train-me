/*---
title: Cold shower
# A goal template: `goal:` front-matter on a task file. This one ships
# with NO body — the zero-friction do-surface. Today renders a single
# log button; each tap records one occurrence toward the daily target.
# No session is ever started.
#
#   type: min  — success fires the moment the target is reached; an
#                unreached day fails at day-end (reconcile).
#   type: max  — the inverse: any log past the target fails immediately
#                (a prohibition is `type: max, count: 0`), and staying
#                under until day-end fires success.
#
# To log time instead of occurrences, set `minutes:` instead of `count:`
# (see task-goal-time.js) — the day's total becomes minutes, and every
# log carries an amount.
goal:
  every: day
  type: min
  count: 3
success: { "type": "points", "delta": 5 }
failure: { "type": "points", "delta": -10 }
---*/
