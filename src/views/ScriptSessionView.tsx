/**
 * The scripted session runner.
 *
 * The run lives in Rust now: `v2_start_run` starts the run context
 * (the body/vars never cross to the webview), the Stage renders the
 * run's widgets off the event stream, and `tm-run-settled` carries the
 * outcome (with the fired action lines + balance). Give up tears the
 * context down AND honestly fails the run (`tm_give_up`); navigating
 * away tears it down without touching the engine (the occurrence stays
 * resumable). The engine still owns occurrence claiming, limits,
 * cooldowns, actions, and points — this view only renders and reports.
 */

import { useCallback, useEffect, useRef, useState, useSyncExternalStore } from "react";
import { invoke } from "@tauri-apps/api/core";
import { ArrowLeft, Pause, Play, Square } from "lucide-react";
import { Button } from "@/components/ui/button";
import { Spinner } from "@/components/ui/spinner";
import {
  getRunRenderer,
  onRunSettled,
  releaseRunRenderer,
  type RunSettledEvent,
} from "@/lib/runtime/runRenderer";
import { getRunAudio, releaseRunAudio } from "@/lib/runtime/scriptHandle";
import { displayPct, useRenderStore } from "@/lib/renderRegistry";
import { startRun, type SessionRequest } from "@/lib/v2";
import type { View } from "@/lib/views";
import { Stage } from "@/widgets/stage";

interface Props {
  request: SessionRequest | null;
  navigate: (v: View) => void;
}

type Phase =
  | { stage: "loading" }
  | { stage: "error"; message: string }
  | { stage: "running"; runId: string; title: string }
  | { stage: "outcome"; outcome: RunSettledEvent; failed: boolean; reason: string | null };

export function ScriptSessionView({ request, navigate }: Props) {
  const [phase, setPhase] = useState<Phase>({ stage: "loading" });
  /** Guards double-settles (give-up races the run's own settle event). */
  const settledRef = useRef<string | null>(null);

  const showOutcome = useCallback((e: RunSettledEvent) => {
    if (settledRef.current === e.run_id) return;
    settledRef.current = e.run_id;
    releaseRunRenderer(e.run_id);
    releaseRunAudio(e.run_id);
    setPhase({
      stage: "outcome",
      outcome: e,
      failed: !e.ok,
      reason: e.ok ? null : e.reason ?? "run failed",
    });
  }, []);

  useEffect(() => {
    if (!request) return;
    let cancelled = false;
    let unlisten: (() => void) | null = null;
    settledRef.current = null;
    setPhase({ stage: "loading" });

    startRun(request.kind, request.ref, request.occurrence)
      .then(async (run) => {
        if (cancelled) {
          // Nobody is watching anymore — tear the context down (the
          // occurrence stays resumable; nothing recorded).
          void invoke("tm_teardown_run", { runId: run.run_id }).catch(() => undefined);
          return;
        }
        setPhase({ stage: "running", runId: run.run_id, title: run.title });
        unlisten = await onRunSettled(run.run_id, showOutcome);
      })
      .catch((e) => {
        if (!cancelled) setPhase({ stage: "error", message: String(e) });
      });

    return () => {
      cancelled = true;
      unlisten?.();
    };
  }, [request, showOutcome]);

  // Best-effort screen wake lock while a session runs so `wait` and
  // timeframe enforcement don't fight a blanking screen.
  const running = phase.stage === "running" ? phase.runId : null;
  useEffect(() => {
    if (!running) return;
    let sentinel: { release?: () => Promise<void> } | null = null;
    const nav = navigator as Navigator & {
      wakeLock?: { request: (type: "screen") => Promise<{ release: () => Promise<void> }> };
    };
    nav.wakeLock
      ?.request("screen")
      .then((s) => {
        sentinel = s;
      })
      .catch(() => undefined);
    return () => {
      void sentinel?.release?.().catch(() => undefined);
      // Navigating away mid-run: teardown without an engine fail (the
      // run stays resumable — the same contract as closing the old
      // sandbox).
      if (settledRef.current === null) {
        void invoke("tm_teardown_run", { runId: running }).catch(() => undefined);
      }
      releaseRunRenderer(running);
      releaseRunAudio(running);
    };
  }, [running]);

  if (!request) {
    return (
      <Empty
        message="No session requested."
        onBack={() => navigate("today")}
      />
    );
  }
  if (phase.stage === "loading") {
    return (
      <div className="flex-1 grid place-items-center">
        <Spinner className="size-6" />
      </div>
    );
  }
  if (phase.stage === "error") {
    return <Empty message={phase.message} onBack={() => navigate("today")} />;
  }
  if (phase.stage === "outcome") {
    const { outcome, failed, reason } = phase;
    const lines = outcome.lines ?? [];
    const balance = outcome.balance;
    return (
      <div className="flex-1 overflow-y-auto p-6 max-w-lg mx-auto space-y-4">
        <h1 className="text-xl font-bold">{failed ? "Run failed" : "Run complete"}</h1>
        {failed && reason && (
          <div className="rounded-lg border border-[var(--color-danger)] p-3 text-sm">
            {reason}
          </div>
        )}
        <div className="rounded-lg border border-[var(--color-border)] p-4 space-y-1 text-sm">
          {lines.length === 0 && <div className="text-muted-foreground">No actions fired.</div>}
          {lines.map((line, i) => (
            <div key={i}>{line}</div>
          ))}
        </div>
        {typeof balance === "number" && (
          <div className="text-sm text-muted-foreground">Points balance: {balance}</div>
        )}
        <Button onClick={() => navigate("today")}>
          <ArrowLeft className="size-4" /> Back to Today
        </Button>
      </div>
    );
  }

  const giveUp = async () => {
    if (!window.confirm("Give up this run? The failure actions will fire.")) return;
    // Teardown + honest engine fail, Rust-side. The settle event (or the
    // command's own result) drives the outcome screen.
    try {
      const outcome = await invoke<{ lines: string[]; balance: number }>("tm_give_up", {
        runId: phase.runId,
      });
      showOutcome({
        run_id: phase.runId,
        ok: false,
        reason: "gave up",
        lines: outcome.lines,
        balance: outcome.balance,
      });
    } catch (e) {
      setPhase({ stage: "error", message: String(e) });
    }
  };

  return (
    <div className="flex-1 flex flex-col overflow-hidden">
      <RunHeader runId={phase.runId} title={phase.title} onGiveUp={() => void giveUp()} />

      {/* The stage: widgets the script shows render here, live — a
          vertical flow of self-sizing blocks this scroll host lists. */}
      <Stage runId={phase.runId} className="mx-auto w-full flex-1 min-h-0 px-4 pb-6" />

      {/* Session audio chrome: one row per preparing/audible script. */}
      <AudioStrip runId={phase.runId} />
    </div>
  );
}

// ── Header ──────────────────────────────────────────────────────────────────

function RunHeader({
  runId,
  title,
  onGiveUp,
}: {
  runId: string;
  title: string;
  onGiveUp: () => void;
}) {
  const renderer = getRunRenderer(runId);
  useSyncExternalStore(renderer.subscribe, renderer.getVersion, renderer.getVersion);
  // Forced REC indicator: any live voice widget whose `recording` state
  // flag is set (pushed by the widget; app chrome — the script cannot
  // turn the dot on or off).
  const voiceRecording = renderer.voiceRecording();

  return (
    <div className="max-w-2xl w-full mx-auto px-4 pt-6 pb-2 flex items-center justify-between gap-4">
      <div className="flex min-w-0 items-center gap-3">
        <h1 className="truncate text-lg font-bold">{title}</h1>
        {voiceRecording && (
          <span
            className="flex shrink-0 items-center gap-1.5 text-xs font-semibold text-[var(--color-danger)]"
            aria-live="polite"
          >
            <span className="relative flex size-2">
              <span className="absolute inline-flex h-full w-full animate-ping rounded-full bg-[var(--color-danger)] opacity-75" />
              <span className="relative inline-flex size-2 rounded-full bg-[var(--color-danger)]" />
            </span>
            REC
          </span>
        )}
      </div>
      <Button
        variant="ghost"
        className="shrink-0 text-[var(--color-danger)]"
        onClick={onGiveUp}
      >
        Give up
      </Button>
    </div>
  );
}

// ── Audio chrome ────────────────────────────────────────────────────────────

const EMPTY_ROWS: readonly never[] = [];

const basename = (p: string): string => p.split("/").pop() ?? p;

/** `1:23` / `12:03` — nominal seconds to a clock readout. */
function secsClock(secs: number): string {
  const s = Math.max(0, Math.round(secs));
  const h = Math.floor(s / 3600);
  const m = Math.floor((s % 3600) / 60);
  const sec = s % 60;
  const two = (n: number) => String(n).padStart(2, "0");
  return h > 0 ? `${h}:${two(m)}:${two(sec)}` : `${m}:${two(sec)}`;
}

/**
 * The mini-player strip: a render-progress pill per script being
 * prepared (fed by the app-wide render registry — renders happen
 * Rust-side but report through the same events) and, once audible, a
 * row with title, position/duration, and pause/resume/stop. The buttons
 * route through Rust (`tm_audio_control`) so the script's own
 * `end`/waiter promises settle exactly like its methods.
 */
function AudioStrip({ runId }: { runId: string }) {
  const audio = getRunAudio(runId);
  const rows = useSyncExternalStore(
    audio.subscribe,
    audio.getRows,
    () => EMPTY_ROWS,
  );
  const renders = useRenderStore();
  if (rows.length === 0) return null;
  return (
    <div className="border-t border-[var(--color-border)] max-w-2xl w-full mx-auto px-4 py-2 space-y-1">
      {rows.map((row) => {
        if (row.phase === "preparing") {
          const render = renders.get(row.src) ?? null;
          const pct = render && render.total > 0 ? displayPct(render) : null;
          return (
            <div
              key={row.id}
              className="flex items-center gap-2 text-xs text-muted-foreground"
            >
              <Spinner className="size-3" />
              <span className="truncate font-medium text-foreground">
                ♪ {basename(row.src)}
              </span>
              <span className="truncate">{render?.label || "rendering…"}</span>
              {pct != null && <span className="tabular-nums shrink-0">{pct}%</span>}
            </div>
          );
        }
        return (
          <div key={row.id} className="flex items-center gap-2 text-xs">
            <span className="truncate font-medium flex-1">♪ {basename(row.src)}</span>
            <span className="tabular-nums text-muted-foreground shrink-0">
              {secsClock(row.position)} /{" "}
              {Number.isFinite(row.duration) ? secsClock(row.duration) : "∞"}
            </span>
            <div className="flex items-center gap-0.5 shrink-0">
              {row.phase === "playing" ? (
                <Button
                  variant="ghost"
                  size="icon-xs"
                  aria-label="Pause audio"
                  onClick={() => audio.control(row.id, "pause")}
                >
                  <Pause className="size-3.5" />
                </Button>
              ) : (
                <Button
                  variant="ghost"
                  size="icon-xs"
                  aria-label="Resume audio"
                  onClick={() => audio.control(row.id, "resume")}
                >
                  <Play className="size-3.5" />
                </Button>
              )}
              <Button
                variant="ghost"
                size="icon-xs"
                aria-label="Stop audio"
                onClick={() => audio.control(row.id, "stop")}
              >
                <Square className="size-3" />
              </Button>
            </div>
          </div>
        );
      })}
    </div>
  );
}

function Empty({ message, onBack }: { message: string; onBack: () => void }) {
  return (
    <div className="flex-1 grid place-items-center p-6">
      <div className="text-center space-y-3 max-w-sm">
        <div className="text-sm text-muted-foreground">{message}</div>
        <Button variant="outline" onClick={onBack}>
          <ArrowLeft className="size-4" /> Back to Today
        </Button>
      </div>
    </div>
  );
}
