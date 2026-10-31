/**
 * `slider` — a labeled range that reports while it moves.
 *
 * Props: `min`, `max` (required), optional `step` (default 1),
 * `label`, `initial` (default: the midpoint, snapped to the step
 * grid). State is the current `value` (normalized at `show` — clamped
 * and snapped). Dragging emits `change` with the number and mirrors it
 * into `w.state.value`. There is no done: the slider reports until the
 * script hides it; `await w.done` only resolves via removal (`null`).
 */

import { useState } from "react";
import type { WidgetComponentProps } from "@/widgets/registry";

export interface SliderWidgetProps {
  min: number;
  max: number;
  step?: number;
  label?: string;
  /** Pre-normalized by validation: clamped and snapped to the grid. */
  initial: number;
}

/** Clamp into [min, max] and snap to the step grid, shedding float dust. */
export function SliderWidget({
  props,
  control,
}: WidgetComponentProps<SliderWidgetProps>) {
  const [value, setValue] = useState(props.initial);

  const change = (raw: string) => {
    const next = Number(raw);
    if (Number.isNaN(next)) return;
    setValue(next);
    control.setState({ value: next });
    control.emit("change", next);
  };

  return (
    <div className="flex h-full flex-col justify-center gap-2 rounded-xl border border-[var(--color-border)] bg-[var(--color-background)] p-4">
      <div className="flex justify-between text-xs text-[var(--color-muted-foreground)]">
        <span>{props.label ?? "Rating"}</span>
        <span className="font-semibold tabular-nums">{value}</span>
      </div>
      <input
        type="range"
        min={props.min}
        max={props.max}
        step={props.step}
        value={value}
        onChange={(e) => change(e.target.value)}
        className="w-full accent-[var(--color-pink-500)]"
      />
    </div>
  );
}
