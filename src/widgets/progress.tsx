/**
 * `progress` — a labeled determinate bar.
 *
 * Props: `value` (0..1, required), optional `label`, `tone`
 * (`info`/`warn`/`danger`/`success`), `striped` (animated candy stripes).
 * No events and no done — it displays until removed (`w.done` resolves
 * `null`). The script updates it with `w.set({ value })`; the script-
 * visible state mirrors `{ value }`.
 *
 * Props arrive Rust-validated (`js/widgets.rs`).
 */

import { useEffect } from "react";
import type { WidgetComponentProps } from "@/widgets/registry";

export type ProgressTone = "info" | "warn" | "danger" | "success";

export interface ProgressWidgetProps {
  value: number;
  label?: string;
  tone: ProgressTone;
  striped: boolean;
}

/** Tone → CSS color variable (the app's status tokens; info is the accent). */
export function toneColor(tone: ProgressTone | "info"): string {
  switch (tone) {
    case "warn":
      return "var(--color-warning)";
    case "danger":
      return "var(--color-danger)";
    case "success":
      return "var(--color-success)";
    default:
      return "var(--color-pink-500)";
  }
}

export function ProgressWidget({
  props,
  control,
}: WidgetComponentProps<ProgressWidgetProps>) {
  // Mirror the script-visible state ({ value }) whenever the props move.
  useEffect(() => {
    control.setState({ value: props.value });
  }, [control, props.value]);

  const pct = Math.round(Math.min(1, Math.max(0, props.value)) * 100);
  const color = toneColor(props.tone);

  return (
    <div className="rounded-xl border border-[var(--color-border)] bg-[var(--color-background)] p-4">
      <div className="mb-2 flex items-baseline justify-between gap-3">
        <span className="text-xs font-semibold uppercase tracking-wide text-[var(--color-muted-foreground)]">
          {props.label ?? "Progress"}
        </span>
        <span className="text-sm font-semibold tabular-nums">{pct}%</span>
      </div>
      <div
        className="h-3 w-full overflow-hidden rounded-full bg-[var(--color-surface-muted)] ring-1 ring-inset ring-[var(--color-border)]"
        role="progressbar"
        aria-valuemin={0}
        aria-valuemax={100}
        aria-valuenow={pct}
      >
        <div
          className={`h-full rounded-full transition-[width] duration-500 ${
            props.striped ? "progress-stripes" : ""
          }`}
          style={{ width: `${pct}%`, backgroundColor: color }}
        />
      </div>
    </div>
  );
}
