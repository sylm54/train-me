/**
 * v2 "Today" dashboard: everything the engine says is currently relevant —
 * due/on-demand routines, goal templates, open task instances, the store,
 * pending script actions, and the points/economy overview.
 *
 * Reconciles on mount (and on every `v2-reconciled` engine event) so the
 * ledger state shown here is always post-reconciliation. Goals open an
 * inspector (actions + per-day history); anything referencing audio can
 * be pre-rendered right here without starting it.
 */

import { useCallback, useEffect, useState } from "react";
import { listen } from "@tauri-apps/api/event";
import {
  CalendarClock,
  ChevronRight,
  Coins,
  Loader2,
  Play,
  Shield,
  ShoppingCart,
  Timer,
  Volume2,
} from "lucide-react";
import { Button } from "@/components/ui/button";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogTitle,
} from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { AudioPlayerOverlay } from "@/components/AudioPlayerOverlay";
import { ChastityStatusChip } from "@/components/ChastityStatusChip";
import { DayTimeline } from "@/components/DayTimeline";
import { parseSchedule } from "@/lib/cron";
import { humanDuration } from "@/lib/v2";
import {
  debugSetTimeOffset,
  debugTimeState,
  debugToolsEnabled,
  describeAction,
  dismissPending,
  fetchGoalDetail,
  fetchSummary,
  goalLog,
  listScreens,
  prerender,
  purchase,
  reconcile,
  resolveTaskInstance,
  startRun,
  templateToPath,
  type DebugTimeState,
  type GoalCard,
  type GoalDetail,
  type ScreenCard,
  type TimelineItem,
  type V2Summary,
} from "@/lib/v2";

interface Props {
  onRequestSession: (request: {
    kind: "routine" | "task";
    ref: string;
    occurrence?: string;
  }) => void;
  /** Open a screen (`screens/*.js` — the ScreenView host). */
  onOpenScreen: (path: string) => void;
}

function formatDue(ts: string): string {
  const d = new Date(ts);
  return d.toLocaleString(undefined, { hour: "2-digit", minute: "2-digit", month: "short", day: "numeric" });
}

export function TodayView({ onRequestSession, onOpenScreen }: Props) {
  const [summary, setSummary] = useState<V2Summary | null>(null);
  const [screens, setScreens] = useState<ScreenCard[]>([]);
  const [error, setError] = useState<string | null>(null);
  const [flash, setFlash] = useState<string[]>([]);
  const [playing, setPlaying] = useState<string | null>(null);
  // Goal inspector (path null = closed).
  const [goalDetail, setGoalDetail] = useState<GoalDetail | null>(null);
  const [goalPath, setGoalPath] = useState<string | null>(null);
  const [goalBusy, setGoalBusy] = useState(false);
  // Minutes-goal log prompt (null = closed; count goals log one per tap).
  const [logTarget, setLogTarget] = useState<GoalCard | null>(null);
  const [logMinutes, setLogMinutes] = useState("10");
  // Prerender target in flight ("all" or a container path).
  const [prerendering, setPrerendering] = useState<string | null>(null);
  // Debug time machine (debug builds only; null = unavailable/release).
  const [debugTime, setDebugTime] = useState<DebugTimeState | null>(null);

  const refresh = useCallback(() => {
    fetchSummary()
      .then(setSummary)
      .catch((e) => setError(String(e)));
    // Screens are static files; a cheap re-parse keeps titles/diags
    // current with framework edits.
    listScreens()
      .then(setScreens)
      .catch(() => undefined);
  }, []);

  useEffect(() => {
    void reconcile().catch(() => undefined);
    refresh();
    const un = listen("v2-reconciled", () => refresh());
    let alive = true;
    debugToolsEnabled()
      .then(async (enabled) => {
        if (!enabled || !alive) return;
        setDebugTime(await debugTimeState());
      })
      .catch(() => undefined);
    return () => {
      alive = false;
      void un.then((f) => f());
    };
  }, [refresh]);

  const showLines = (lines: string[]) => {
    setFlash(lines);
    if (lines.length > 0) {
      window.setTimeout(() => setFlash([]), 6000);
    }
    refresh();
  };

  const startRoutine = async (path: string, occurrence?: string) => {
    try {
      await startRun("routine", path, occurrence);
      onRequestSession({ kind: "routine", ref: path, occurrence });
    } catch (e) {
      showLines([String(e)]);
    }
  };

  const startTask = async (iid: string) => {
    try {
      await startRun("task", iid);
      onRequestSession({ kind: "task", ref: iid });
    } catch (e) {
      showLines([String(e)]);
    }
  };

  // ── Day timeline ─────────────────────────────────────────────────────

  /** Start/resume the routine behind a timeline block (same paths as the
   * routine cards — the timetable is another door into the engine). */
  const activateTimelineItem = async (item: TimelineItem) => {
    const card = summary?.routines.find((r) => r.path === item.container);
    if (!card) return;
    if (card.in_progress) {
      onRequestSession({ kind: "routine", ref: card.path });
      return;
    }
    if (card.locked) {
      showLines([`${card.title}: ${card.locked}`]);
      return;
    }
    await startRoutine(
      card.path,
      item.status === "pending" ? item.occurrence : card.current?.occurrence,
    );
  };

  // ── Debug time machine (debug builds only) ───────────────────────────

  const setDebugOffset = async (secs: number) => {
    try {
      setDebugTime(await debugSetTimeOffset(secs));
      // Same reconcile the app runs on every view open — this is what turns
      // a skip into due occurrences, lapses, and rolled-over goal days.
      await reconcile();
      refresh();
    } catch (e) {
      showLines([String(e)]);
    }
  };

  // ── Goal inspector ──────────────────────────────────────────────────

  const openGoal = async (path: string) => {
    setGoalBusy(true);
    setGoalDetail(null);
    setGoalPath(path);
    try {
      setGoalDetail(await fetchGoalDetail(path));
    } catch (e) {
      showLines([String(e)]);
      setGoalPath(null);
    } finally {
      setGoalBusy(false);
    }
  };

  const closeGoal = () => {
    setGoalDetail(null);
    setGoalPath(null);
  };

  /** Start a session for a goal template that carries a body — its
   * completion marks progress on the same daily goal (the do-surface is
   * orthogonal to the accounting). Assigns a fresh instance first; the
   * `task` action cannot (goal templates wear one hat). */
  const startGoalSession = async (card: GoalCard) => {
    try {
      const ref = await resolveTaskInstance(card.path, true);
      const iid = ref.iid;
      if (!iid) throw new Error("no instance assigned");
      await startRun("task", iid);
      onRequestSession({ kind: "task", ref: iid });
    } catch (e) {
      showLines([String(e)]);
    }
  };

  // ── Minutes-goal log prompt ─────────────────────────────────────────

  const submitMinutesLog = async () => {
    if (!logTarget) return;
    const m = Math.round(Number(logMinutes));
    if (!Number.isFinite(m) || m < 1 || m > 1440) return;
    try {
      const res = await goalLog(logTarget.path, m);
      setLogTarget(null);
      showLines(res.lines);
    } catch (e) {
      showLines([String(e)]);
    }
  };

  // ── Prerender (per-item + full sandbox sweep) ────────────────────────

  const runPrerender = async (key: string, paths?: string[]) => {
    if (prerendering) return;
    setPrerendering(key);
    try {
      const r = await prerender(paths);
      const visualLines = [
        ...(r.visuals.prefetched > 0
          ? [`Fetched ${r.visuals.prefetched} visual clip set${r.visuals.prefetched === 1 ? "" : "s"}.`]
          : []),
        ...r.visuals.errors.slice(0, 2).map((e) => `visual: ${e}`),
      ];
      if (r.model_missing) {
        showLines([
          "TTS model not downloaded yet — download it (TTS Studio) and pre-render will run in the background.",
        ]);
      } else if (r.rendered.length === 0 && r.errors.length === 0) {
        showLines([
          r.referenced === 0
            ? "No audio scripts in the sandbox right now."
            : `Audio already rendered — ${r.fresh} script${r.fresh === 1 ? "" : "s"} up to date.`,
          ...visualLines,
        ]);
      } else {
        showLines([
          `Rendered ${r.rendered.length} script${r.rendered.length === 1 ? "" : "s"}${
            r.fresh > 0 ? ` (${r.fresh} already up to date)` : ""
          }.`,
          ...visualLines,
          ...r.errors.slice(0, 3).map((e) => `error: ${e}`),
        ]);
      }
    } catch (e) {
      showLines([String(e)]);
    } finally {
      setPrerendering(null);
    }
  };

  const prerenderButton = (key: string, paths?: string[], label?: string) => {
    const busy = prerendering === key;
    const anyBusy = prerendering !== null;
    return (
      <Button
        size="sm"
        variant="outline"
        disabled={anyBusy}
        title={label ?? "Pre-render audio"}
        onClick={(e) => {
          e.stopPropagation();
          void runPrerender(key, paths);
        }}
      >
        {busy ? <Loader2 className="size-3.5 animate-spin" /> : <Volume2 className="size-3.5" />}
        {label}
      </Button>
    );
  };

  if (error) {
    return (
      <div className="flex-1 grid place-items-center p-6 text-sm text-[var(--color-danger)]">
        {error}
      </div>
    );
  }
  if (!summary) {
    return <div className="flex-1 grid place-items-center text-sm text-muted-foreground">Loading…</div>;
  }

  const hasContent =
    summary.routines.length +
      summary.goals.length +
      summary.tasks.length +
      summary.store.length +
      summary.pending.length >
    0;

  // Routines with a slot on today's timeline live there (the timetable is
  // their card); the list below keeps on-demand routines and scheduled ones
  // with no occurrence today (e.g. a weekly routine on its off-day).
  const timelineContainers = new Set(
    summary.timeline.filter((t) => !t.adhoc).map((t) => t.container),
  );
  const listedRoutines = summary.routines.filter(
    (r) => r.on_demand || !timelineContainers.has(r.path),
  );
  const hasScheduled = summary.routines.some((r) => !r.on_demand);

  const debugOffset = debugTime?.offset_secs ?? 0;

  const anyAudio =
    summary.routines.some((r) => r.audio.length > 0) ||
    summary.goals.some((g) => g.audio.length > 0) ||
    summary.tasks.some((t) => t.audio.length > 0) ||
    summary.store.some((s) => s.audio.length > 0);

  return (
    <div className="flex-1 overflow-y-auto">
      <div className="max-w-2xl mx-auto px-4 py-6 space-y-8 pb-16">
        {/* Economy header */}
        <div className="flex flex-wrap items-center gap-3">
          <div className="flex items-center gap-2 rounded-full border border-[var(--color-border)] px-4 py-1.5">
            <Coins className="size-4 text-[var(--color-pink-500)]" />
            <span className="text-lg font-bold tabular-nums">{summary.balance}</span>
            <span className="text-xs text-muted-foreground">points</span>
          </div>
          {/* Chastity status — the app-level surface (chip + popover). */}
          <ChastityStatusChip />
          {summary.exemptions.map((ex, i) => (
            <div
              key={i}
              className="flex items-center gap-1.5 rounded-full border border-[var(--color-border)] px-3 py-1.5 text-xs"
            >
              <Shield className="size-3.5" />
              {ex.scope} until {formatDue(ex.until)}
            </div>
          ))}
          <div className="ml-auto">
            {anyAudio && prerenderButton("all", undefined, "Pre-render audio")}
          </div>
        </div>

        {flash.length > 0 && (
          <div className="rounded-lg border border-[var(--color-border)] bg-[var(--color-surface-muted)] p-3 text-sm space-y-1">
            {flash.map((line, i) => (
              <div key={i}>{line}</div>
            ))}
          </div>
        )}

        {/* Debug time machine banner (debug builds only) */}
        {debugTime && debugOffset !== 0 && (
          <div className="flex flex-wrap items-center gap-2 rounded-lg border border-dashed border-[var(--color-pink-400)] bg-[var(--color-pink-50)] px-3 py-2 text-xs">
            <Timer className="size-3.5 text-[var(--color-pink-700)]" />
            <span>
              Debug clock{" "}
              <span className="font-semibold tabular-nums">
                {debugOffset > 0 ? "+" : "−"}
                {humanDuration(Math.abs(debugOffset))}
              </span>{" "}
              — engine time{" "}
              <span className="font-semibold tabular-nums">
                {new Date(debugTime.engine_now).toLocaleTimeString(undefined, {
                  hour: "2-digit",
                  minute: "2-digit",
                })}
              </span>
            </span>
            <Button
              size="sm"
              variant="outline"
              className="ml-auto h-6 px-2 text-xs"
              onClick={() => void setDebugOffset(0)}
            >
              Back to real time
            </Button>
          </div>
        )}

        {/* Day timetable — today's routine occurrences on a 24h timeline */}
        {(hasScheduled || summary.timeline.length > 0) && (
          <Section title="Today's schedule">
            <DayTimeline
              items={summary.timeline}
              clockOffsetSecs={debugOffset}
              onActivate={(item) => void activateTimelineItem(item)}
            />
          </Section>
        )}

        {!hasContent && (
          <div className="rounded-lg border border-dashed border-[var(--color-border)] p-8 text-center text-sm text-muted-foreground">
            Nothing here yet. The agent creates routines, tasks and goals, and
            store entries (see FORMAT.md) — ask it to set up your program.
          </div>
        )}

        {/* Pending scripts (queued by `script` actions) */}
        {summary.pending.length > 0 && (
          <Section title="Queued for you">
            {summary.pending.map((p) => (
              <div
                key={p.id}
                className="flex items-center gap-3 rounded-lg border border-[var(--color-border)] p-3"
              >
                <div className="flex-1 text-sm truncate">{p.payload}</div>
                <Button size="sm" variant="outline" onClick={() => setPlaying(p.payload)}>
                  <Play className="size-3.5" /> Play
                </Button>
                <Button
                  size="sm"
                  variant="ghost"
                  onClick={() => void dismissPending(p.id).then(refresh)}
                >
                  Dismiss
                </Button>
              </div>
            ))}
          </Section>
        )}

        {/* Routines not already on the timeline (on-demand + off-day ones) */}
        {listedRoutines.length > 0 && (
          <Section title="Routines">
            {listedRoutines.map((r) => (
              <div
                key={r.path}
                className="flex items-center gap-3 rounded-lg border border-[var(--color-border)] p-3"
              >
                <div className="flex-1 min-w-0">
                  <div className="text-sm font-medium truncate">{r.title}</div>
                  <div className="text-xs text-muted-foreground flex items-center gap-1">
                    {r.on_demand ? (
                      "on demand"
                    ) : (
                      <>
                        <CalendarClock className="size-3" />
                        {[
                          // Humanized schedule (e.g. "Sunday at 8:00 PM") so
                          // raw cron never surfaces on the card; due info
                          // follows when an occurrence exists.
                          parseSchedule(r.schedule)?.human ?? r.schedule ?? "",
                          r.current
                            ? `due now (until ${formatDue(r.current.window_end)})`
                            : r.next
                              ? `next ${formatDue(r.next.due)}`
                              : null,
                        ]
                          .filter(Boolean)
                          .join(" · ")}
                      </>
                    )}
                    {r.locked && ` · ${r.locked}`}
                  </div>
                </div>
                {r.audio.length > 0 && prerenderButton(r.path, [r.path])}
                {r.in_progress ? (
                  <Button
                    size="sm"
                    onClick={() => onRequestSession({ kind: "routine", ref: r.path })}
                  >
                    Resume
                  </Button>
                ) : (
                  <Button
                    size="sm"
                    disabled={!!r.locked}
                    onClick={() => void startRoutine(r.path, r.current?.occurrence)}
                  >
                    Start
                  </Button>
                )}
              </div>
            ))}
          </Section>
        )}

        {/* Goals — task templates with a `goal:` block. Body-less ones are
            the zero-friction surface: a single log button (count goals) or
            a minutes prompt; nothing starts. A body adds a Start button
            whose completed session marks progress on the same day. */}
        {summary.goals.length > 0 && (
          <Section title="Goals">
            {summary.goals.map((g) => (
              <div
                key={g.path}
                onClick={() => void openGoal(g.path)}
                className="flex items-center gap-3 rounded-lg border border-[var(--color-border)] p-3 cursor-pointer hover:bg-[var(--color-surface-muted)]"
              >
                <div className="flex-1 min-w-0">
                  <div className="text-sm font-medium truncate">{g.title}</div>
                  <div className="text-xs text-muted-foreground">
                    {g.gtype === "max" ? "stay under" : "reach"} {g.target}
                    {g.unit === "minutes" && " min"} · today {g.today_count}
                    {g.unit === "minutes" && " min"}
                    {g.status === "failed" && " · broke"}
                    {g.status === "exempt" && " · exempt"}
                    {g.status === "success" && " · reached"}
                  </div>
                </div>
                {g.audio.length > 0 && prerenderButton(g.path, [g.path])}
                <ChevronRight className="size-4 text-muted-foreground shrink-0" />
                {g.has_body && (
                  <Button
                    size="sm"
                    onClick={(e) => {
                      e.stopPropagation();
                      void startGoalSession(g);
                    }}
                  >
                    Start
                  </Button>
                )}
                <Button
                  size="sm"
                  variant="outline"
                  disabled={g.status !== "open"}
                  onClick={(e) => {
                    e.stopPropagation();
                    if (g.unit === "minutes") {
                      setLogMinutes("10");
                      setLogTarget(g);
                    } else {
                      void goalLog(g.path).then((res) => showLines(res.lines));
                    }
                  }}
                >
                  {g.unit === "minutes" ? "Log time" : "Log"}
                </Button>
              </div>
            ))}
          </Section>
        )}

        {/* Tasks */}
        {summary.tasks.length > 0 && (
          <Section title="Tasks">
            {summary.tasks.map((t) => (
              <div
                key={t.iid}
                className="flex items-center gap-3 rounded-lg border border-[var(--color-border)] p-3"
              >
                <div className="flex-1 min-w-0">
                  <div className="text-sm font-medium truncate">{t.title}</div>
                  <div className="text-xs text-muted-foreground">
                    {t.deadline ? `due ${formatDue(t.deadline)}` : "no deadline"}
                    {t.status === "in_progress" && " · in progress"}
                  </div>
                </div>
                {t.audio.length > 0 && prerenderButton(t.iid, [templateToPath(t.template)])}
                <Button size="sm" onClick={() => void startTask(t.iid)}>
                  Start
                </Button>
              </div>
            ))}
          </Section>
        )}

        {/* Screens — stay-mounted feature pages (screens/*.js). Each opens
            its own run context; navigating between them tears the old one
            down (one mounted screen at a time). A file that doesn't parse
            shows its error and refuses to open. */}
        {screens.length > 0 && (
          <Section title="Screens">
            {screens.map((s) => (
              <div
                key={s.path}
                className="flex items-center gap-3 rounded-lg border border-[var(--color-border)] p-3"
              >
                <div className="flex-1 min-w-0">
                  <div className="text-sm font-medium truncate">{s.title ?? s.path}</div>
                  <div className="text-xs text-muted-foreground truncate">
                    {s.error ?? s.path}
                  </div>
                </div>
                <Button
                  size="sm"
                  disabled={!!s.error}
                  onClick={() => onOpenScreen(s.path)}
                >
                  Open
                </Button>
              </div>
            ))}
          </Section>
        )}

        {/* Store */}
        {summary.store.length > 0 && (
          <Section title="Store">
            {summary.store.map((s) => {
              const affordable = summary.balance >= s.price;
              const outOfStock = s.stock !== null && s.stock <= 0;
              return (
                <div
                  key={s.path}
                  className="flex items-center gap-3 rounded-lg border border-[var(--color-border)] p-3"
                >
                  <div className="flex-1 min-w-0">
                    <div className="text-sm font-medium truncate">{s.title}</div>
                    <div className="text-xs text-muted-foreground truncate">
                      {s.description}
                      {s.stock !== null && ` · stock ${s.stock}`}
                    </div>
                  </div>
                  {s.audio.length > 0 && prerenderButton(s.path, [s.path])}
                  {/* Explicit price tag — always visible next to the buy
                      action, colored by affordability so "why can't I buy
                      this" answers itself. */}
                  <div
                    className={`flex flex-col items-end shrink-0 ${
                      affordable && !outOfStock ? "" : "text-[var(--color-danger)]"
                    }`}
                    title={
                      outOfStock
                        ? "Out of stock"
                        : affordable
                          ? `${s.price} points`
                          : `You need ${s.price - summary.balance} more points`
                    }
                  >
                    <span className="flex items-center gap-1 rounded-full border border-current px-2.5 py-1 text-xs font-semibold tabular-nums">
                      <Coins className="size-3.5" />
                      {s.price} pts
                    </span>
                    {!affordable && !outOfStock && (
                      <span className="mt-1 text-[10px] tabular-nums">
                        need {s.price - summary.balance} more
                      </span>
                    )}
                  </div>
                  <Button
                    size="sm"
                    variant="outline"
                    disabled={!affordable || outOfStock}
                    onClick={() => void purchase(s.path).then((res) => showLines(res.lines))}
                  >
                    <ShoppingCart className="size-3.5" /> Buy
                  </Button>
                </div>
              );
            })}
          </Section>
        )}

        {/* Recent ledger */}
        {summary.ledger.length > 0 && (
          <Section title="Recent points">
            <div className="rounded-lg border border-[var(--color-border)] divide-y divide-[var(--color-border)] text-sm">
              {summary.ledger.map((l, i) => (
                <div key={i} className="flex items-center gap-3 px-3 py-2">
                  <span
                    className={`tabular-nums font-semibold w-12 ${l.delta >= 0 ? "text-[var(--color-pink-500)]" : "text-[var(--color-danger)]"}`}
                  >
                    {l.delta >= 0 ? "+" : ""}
                    {l.delta}
                  </span>
                  <span className="flex-1 truncate text-muted-foreground">{l.reason}</span>
                  <span className="text-xs text-muted-foreground shrink-0">
                    {formatDue(l.ts)}
                  </span>
                </div>
              ))}
            </div>
          </Section>
        )}
      </div>

      {/* Goal inspector */}
      {(goalDetail || goalBusy) && (
        <div className="fixed inset-0 z-50 bg-[var(--color-background)] overflow-y-auto">
          <div className="max-w-2xl mx-auto px-4 py-6 space-y-6">
            <div className="flex items-center justify-between gap-3">
              <h2 className="text-lg font-bold truncate">
                {goalDetail?.title ?? "Goal"}
              </h2>
              <Button variant="ghost" size="sm" onClick={closeGoal}>
                Close
              </Button>
            </div>

            {goalBusy && !goalDetail && (
              <div className="grid place-items-center py-10">
                <Loader2 className="size-6 animate-spin" />
              </div>
            )}

            {goalDetail && (
              <>
                <div className="rounded-lg border border-[var(--color-border)] p-4 space-y-3 text-sm">
                  <div className="flex flex-wrap gap-2 text-xs">
                    <span className="rounded-full border border-[var(--color-border)] px-3 py-1">
                      {goalDetail.goal.gtype === "max" ? "stay under" : "reach"}{" "}
                      {goalDetail.goal.minutes ?? goalDetail.goal.count}
                      {goalDetail.goal.minutes != null && " min"} / day
                    </span>
                    {(() => {
                      const card = summary.goals.find((g) => g.path === goalPath);
                      return card ? (
                        <span className="rounded-full border border-[var(--color-border)] px-3 py-1">
                          today {card.today_count} ·{" "}
                          {card.status === "open"
                            ? "in progress"
                            : card.status === "success"
                              ? "reached"
                              : card.status === "exempt"
                                ? "exempt"
                                : "broke"}
                        </span>
                      ) : null;
                    })()}
                  </div>

                  <div className="space-y-1">
                    <div className="text-xs font-semibold uppercase tracking-wide text-muted-foreground">
                      On success
                    </div>
                    {goalDetail.success.length === 0 ? (
                      <div className="text-xs text-muted-foreground">nothing</div>
                    ) : (
                      goalDetail.success.map((a, i) => (
                        <div key={i} className="text-sm">{describeAction(a)}</div>
                      ))
                    )}
                  </div>

                  <div className="space-y-1">
                    <div className="text-xs font-semibold uppercase tracking-wide text-muted-foreground">
                      On failure
                    </div>
                    {goalDetail.failure.length === 0 ? (
                      <div className="text-xs text-muted-foreground">nothing</div>
                    ) : (
                      goalDetail.failure.map((a, i) => (
                        <div key={i} className="text-sm">{describeAction(a)}</div>
                      ))
                    )}
                  </div>

                  {(() => {
                    const card = summary.goals.find((g) => g.path === goalPath);
                    return card && card.audio.length > 0 ? (
                      <div>{prerenderButton(card.path, [card.path], "Pre-render audio")}</div>
                    ) : null;
                  })()}
                </div>

                <Section title="History">
                  {goalDetail.history.length === 0 ? (
                    <div className="text-xs text-muted-foreground">
                      No recorded days yet.
                    </div>
                  ) : (
                    <div className="rounded-lg border border-[var(--color-border)] divide-y divide-[var(--color-border)] text-sm">
                      {goalDetail.history.map((d) => (
                        <div key={d.day} className="flex items-center gap-3 px-3 py-2">
                          <span className="flex-1 tabular-nums">{d.day}</span>
                          <span className="text-muted-foreground tabular-nums">
                            {d.count}
                            {goalDetail.goal.minutes != null ? "m" : "×"}
                          </span>
                          <span
                            className={`text-xs w-16 text-right ${
                              d.status === "failed"
                                ? "text-[var(--color-danger)]"
                                : d.status === "success"
                                  ? "text-[var(--color-pink-500)]"
                                  : "text-muted-foreground"
                            }`}
                          >
                            {d.status === "failed"
                              ? "broke"
                              : d.status === "success"
                                ? "reached"
                                : d.status === "exempt"
                                  ? "exempt"
                                  : "open"}
                          </span>
                        </div>
                      ))}
                    </div>
                  )}
                </Section>
              </>
            )}
          </div>
        </div>
      )}

      {/* Minutes-goal log prompt: the amount is the whole point of a
          time goal, so ask instead of ticking one per tap. */}
      <Dialog
        open={logTarget !== null}
        onOpenChange={(o) => {
          if (!o) setLogTarget(null);
        }}
      >
        <DialogContent className="sm:max-w-sm">
          <DialogTitle>Log minutes</DialogTitle>
          <DialogDescription>
            {logTarget?.title} — today {logTarget?.today_count ?? 0} / {logTarget?.target ?? 0} min
          </DialogDescription>
          <Input
            type="number"
            min={1}
            max={1440}
            value={logMinutes}
            autoFocus
            onChange={(e) => setLogMinutes(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === "Enter") void submitMinutesLog();
            }}
          />
          <DialogFooter>
            <Button variant="ghost" size="sm" onClick={() => setLogTarget(null)}>
              Cancel
            </Button>
            <Button size="sm" disabled={!(Number(logMinutes) >= 1)} onClick={() => void submitMinutesLog()}>
              Log
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>

      {playing && (
        <AudioPlayerOverlay src={playing} onClose={() => setPlaying(null)} />
      )}
    </div>
  );
}

function Section({ title, children }: { title: string; children: React.ReactNode }) {
  return (
    <section className="space-y-2">
      <h2 className="text-xs font-semibold uppercase tracking-wide text-muted-foreground">
        {title}
      </h2>
      <div className="space-y-2">{children}</div>
    </section>
  );
}
