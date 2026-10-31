/**
 * The run audio chrome: one row per preparing/audible script.
 *
 * Shared by the session runner and ScreenView — any mounted run surface
 * shows the same strip. A render-progress pill per script being
 * prepared (fed by the app-wide render registry — renders happen
 * Rust-side but report through the same events) and, once audible, a
 * row with title, position/duration, and pause/resume/stop. The buttons
 * route through Rust (`tm_audio_control`) so the script's own
 * `end`/waiter promises settle exactly like its methods.
 */

import { useSyncExternalStore } from "react";
import { Pause, Play, Square } from "lucide-react";
import { Button } from "@/components/ui/button";
import { Spinner } from "@/components/ui/spinner";
import { getRunAudio } from "@/lib/runtime/scriptHandle";
import { displayPct, useRenderStore } from "@/lib/renderRegistry";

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

export function AudioStrip({ runId }: { runId: string }) {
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
