/**
 * `chart` — a tiny inline chart for the flow Stage.
 *
 * Props: `kind` (`"sparkline"` | `"bars"`), `data` (numbers, required),
 * optional `min`/`max` scale bounds (defaults: the data's own range),
 * `label`, `tone` (`info`/`warn`/`danger`/`success`). No events and no
 * done — it displays until removed (`w.done` resolves `null`); the
 * script re-renders it with `w.set({ data })` and the script-visible
 * state mirrors `{ data }`.
 *
 * Props arrive Rust-validated (`js/widgets.rs`).
 */

import { useEffect } from "react";
import type { WidgetComponentProps } from "@/widgets/registry";
import { toneColor } from "@/widgets/progress";

export type ChartTone = "info" | "warn" | "danger" | "success";

export interface ChartWidgetProps {
  kind: "sparkline" | "bars";
  data: number[];
  min?: number;
  max?: number;
  label?: string;
  tone: ChartTone;
}

/** Scale bounds: the explicit ones win; absent ones come from the data. */
function bounds(data: number[], min?: number, max?: number): { lo: number; hi: number } {
  let lo = min;
  let hi = max;
  if (lo === undefined || hi === undefined) {
    const dMin = Math.min(...data);
    const dMax = Math.max(...data);
    lo = lo ?? (dMin === dMax ? dMin - 1 : dMin);
    hi = hi ?? (dMin === dMax ? dMax + 1 : dMax);
  }
  if (hi === lo) hi = lo + 1;
  return { lo, hi };
}

const H = 64;
const W = 240;

export function ChartWidget({
  props,
  control,
}: WidgetComponentProps<ChartWidgetProps>) {
  // Mirror the script-visible state ({ data }) whenever the data moves.
  useEffect(() => {
    control.setState({ data: props.data });
  }, [control, props.data]);

  const { lo, hi } = bounds(props.data, props.min, props.max);
  const color = toneColor(props.tone);
  const span = hi - lo;
  const norm = (v: number) => (v - lo) / span;

  return (
    <div className="rounded-xl border border-[var(--color-border)] bg-[var(--color-background)] p-4">
      {props.label !== undefined && (
        <h2 className="mb-2 text-xs font-semibold uppercase tracking-wide text-[var(--color-muted-foreground)]">
          {props.label}
        </h2>
      )}
      {props.kind === "sparkline" ? (
        <svg
          viewBox={`0 0 ${W} ${H}`}
          className="h-16 w-full"
          preserveAspectRatio="none"
          aria-hidden
        >
          <polyline
            fill="none"
            stroke={color}
            strokeWidth={2.5}
            strokeLinejoin="round"
            strokeLinecap="round"
            points={props.data
              .map((v, i) => {
                const x = props.data.length === 1 ? W / 2 : (i / (props.data.length - 1)) * W;
                return `${x.toFixed(1)},${(H - 4 - norm(v) * (H - 8)).toFixed(1)}`;
              })
              .join(" ")}
          />
        </svg>
      ) : (
        <div className="flex h-16 w-full items-end gap-1" aria-hidden>
          {props.data.map((v, i) => (
            <div
              key={i}
              className="min-w-[3px] flex-1 rounded-t-sm"
              style={{
                height: `${Math.max(2, norm(v) * 100)}%`,
                backgroundColor: color,
              }}
            />
          ))}
        </div>
      )}
    </div>
  );
}
