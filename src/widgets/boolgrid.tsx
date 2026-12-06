/**
 * `boolgrid` — a grid of tick boxes: rows are one dimension, columns
 * another, and any box can be checked. (The tier grid's boolean sibling —
 * no items to place, just yes/no per cell.)
 *
 * Props: `rows`, `cols`, optional `rowLabel` / `colLabel` (what the axes
 * mean), `initial` (`{ [row]: [cols] }` — the boxes that open ticked),
 * `submit` (default "Continue"), `prompt`, and the shared question keys
 * (`hint`, `skip`, `note` — see `question.tsx`). Every tick emits
 * `change` with the checked map and mirrors it into `w.state.checked`.
 * Continue completes the widget — `await w.done` resolves to
 * `{ [row]: [ticked columns] }` (only non-empty rows), or
 * `{ answer, note }` with a notes box.
 */

import { useState } from "react";
import {
  hasNote,
  NoteBox,
  QuestionFooter,
  QuestionHeader,
  QuestionShell,
  wrapAnswer,
  type QuestionProps,
} from "@/widgets/question";
import type { WidgetComponentProps } from "@/widgets/registry";

export interface BoolGridWidgetProps extends QuestionProps {
  rows: string[];
  cols: string[];
  rowLabel?: string;
  colLabel?: string;
  initial: Record<string, string[]>;
  submit: string;
}

export function BoolGridWidget({
  props,
  control,
}: WidgetComponentProps<BoolGridWidgetProps>) {
  const [checked, setChecked] = useState<Record<string, string[]>>(props.initial);
  const [note, setNote] = useState("");

  const toggle = (row: string, col: string) => {
    const rowNow = checked[row] ?? [];
    const on = rowNow.includes(col);
    // Keep `cols` order, whatever the click order was; an all-unticked
    // row leaves the map.
    const next = { ...checked };
    const nextRow = props.cols.filter(
      (c) => (c === col ? !on : rowNow.includes(c)),
    );
    if (nextRow.length > 0) next[row] = nextRow;
    else delete next[row];
    setChecked(next);
    control.setState({ checked: next });
    control.emit("change", next);
  };

  return (
    <QuestionShell>
      <QuestionHeader prompt={props.prompt} hint={props.hint} />
      {props.colLabel !== undefined && (
        <div className="text-xs font-semibold uppercase tracking-wide text-[var(--color-muted-foreground)]">
          {props.colLabel} →
        </div>
      )}
      <div className="overflow-x-auto">
        <table className="w-full border-separate border-spacing-1 text-sm">
          <thead>
            <tr>
              <th className="w-14 min-w-14 text-left text-xs font-semibold text-[var(--color-muted-foreground)]">
                {props.rowLabel}
              </th>
              {props.cols.map((col) => (
                <th
                  key={col}
                  className="min-w-20 px-2 py-1 text-center text-xs font-semibold text-[var(--color-muted-foreground)]"
                >
                  {col}
                </th>
              ))}
            </tr>
          </thead>
          <tbody>
            {props.rows.map((row) => (
              <tr key={row}>
                <th className="rounded-lg bg-[var(--color-surface)] px-2 py-1.5 text-left text-sm font-medium">
                  {row}
                </th>
                {props.cols.map((col) => {
                  const on = (checked[row] ?? []).includes(col);
                  return (
                    <td key={col} className="text-center">
                      <button
                        type="button"
                        role="checkbox"
                        aria-checked={on}
                        aria-label={`${row} — ${col}`}
                        onClick={() => toggle(row, col)}
                        className={[
                          "inline-grid size-7 place-items-center rounded-md border transition-colors",
                          on
                            ? "border-[var(--color-pink-400)] bg-[var(--color-pink-400)] text-white"
                            : "border-[var(--color-border)] bg-[var(--color-surface)] hover:bg-[var(--color-pink-50)]",
                        ].join(" ")}
                      >
                        {on && (
                          <svg viewBox="0 0 12 12" className="size-3" aria-hidden>
                            <path
                              d="M2 6.5 4.5 9 10 3"
                              fill="none"
                              stroke="currentColor"
                              strokeWidth="2"
                              strokeLinecap="round"
                              strokeLinejoin="round"
                            />
                          </svg>
                        )}
                      </button>
                    </td>
                  );
                })}
              </tr>
            ))}
          </tbody>
        </table>
      </div>
      {hasNote(props) && (
        <NoteBox
          placeholder={props.note ?? ""}
          value={note}
          onChange={setNote}
        />
      )}
      <QuestionFooter
        skip={props.skip}
        onSkip={() => control.complete(null)}
        submit={props.submit}
        onSubmit={() => control.complete(wrapAnswer(props, checked, note.trim()))}
      />
    </QuestionShell>
  );
}
