/**
 * `stat` — a compact label/value table card.
 *
 * Props: `rows` (`{ label, value, hint? }[]`, required — values are
 * strings or numbers), optional `title`. Completes on mount like `text`
 * (`await w.done` resolves `true`); the script swaps the rows with
 * `w.set({ rows })`.
 *
 * Props arrive Rust-validated (`js/widgets.rs`).
 */

import { useEffect } from "react";
import type { WidgetComponentProps } from "@/widgets/registry";

export interface StatRow {
  label: string;
  value: string | number | boolean;
  hint?: string;
}

export interface StatWidgetProps {
  rows: StatRow[];
  title?: string;
}

export function StatWidget({
  props,
  control,
}: WidgetComponentProps<StatWidgetProps>) {
  // The completion the header promises: a script parked on `await w.done`
  // never moves again without it.
  useEffect(() => {
    control.complete(true);
  }, [control]);

  return (
    <div className="rounded-xl border border-[var(--color-border)] bg-[var(--color-background)] p-4">
      {props.title !== undefined && (
        <h2 className="mb-2 text-xs font-semibold uppercase tracking-wide text-[var(--color-muted-foreground)]">
          {props.title}
        </h2>
      )}
      <div className="divide-y divide-[var(--color-border)]">
        {props.rows.map((row, i) => (
          <div key={`${row.label}-${i}`} className="flex items-baseline gap-3 py-1.5 first:pt-0 last:pb-0">
            <span className="min-w-0 flex-1 truncate text-sm text-[var(--color-muted-foreground)]">
              {row.label}
            </span>
            {row.hint !== undefined && (
              <span className="shrink-0 text-xs text-[var(--color-muted-foreground)]">
                {row.hint}
              </span>
            )}
            <span className="shrink-0 text-sm font-semibold tabular-nums">
              {typeof row.value === "boolean" ? (row.value ? "yes" : "no") : row.value}
            </span>
          </div>
        ))}
      </div>
    </div>
  );
}
