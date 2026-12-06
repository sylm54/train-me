/**
 * `tiergrid` — a tier list with two axes: rows are one set of tiers and
 * columns another, and every item goes into exactly one cell.
 *
 * Props: `rows` (≥2), `cols` (≥2), `items` (to place), optional
 * `rowLabel` / `colLabel` (what the axes mean), `prompt`, and the shared
 * question keys (`hint`, `skip`, `note` — see `question.tsx`). Items drag
 * (or tap, then tap a cell) out of the pool into a cell — the same
 * machinery as the tier list.
 *
 * Every move mirrors the `{ [row]: { [col]: [items] } }` placement into
 * `w.state.placement` and emits `change`; when the last item lands the
 * widget completes — `await w.done` resolves to that map (only non-empty
 * cells and rows). With a `note` box a Continue button takes the place of
 * the auto-complete and the value is `{ answer, note }`.
 */

import { useState } from "react";
import { PlacementEditor } from "@/components/PlacementEditor";
import { TierLabelCell } from "@/components/TierlistEditor";
import type { TierGridPlacement } from "@/lib/types";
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

export interface TierGridWidgetProps extends QuestionProps {
  rows: string[];
  cols: string[];
  items: string[];
  rowLabel?: string;
  colLabel?: string;
}

/** A cell's zone id: its row and column labels joined on NUL. */
const cellKey = (row: string, col: string) => `${row}\u0000${col}`;

/** `{row: {col: [items]}}` → the editor's flat `{zone: [items]}`. */
function toZones(value: TierGridPlacement | undefined): Record<string, string[]> {
  const out: Record<string, string[]> = {};
  for (const [row, cells] of Object.entries(value ?? {})) {
    for (const [col, list] of Object.entries(cells)) {
      if (list.length > 0) out[cellKey(row, col)] = list;
    }
  }
  return out;
}

/** The editor's flat map → `{row: {col: [items]}}`. */
function fromZones(zones: Record<string, string[]>): TierGridPlacement {
  const out: TierGridPlacement = {};
  for (const [zone, list] of Object.entries(zones)) {
    const sep = zone.indexOf("\u0000");
    const row = zone.slice(0, sep);
    const col = zone.slice(sep + 1);
    (out[row] ??= {})[col] = list;
  }
  return out;
}

export function TierGridWidget({
  props,
  control,
}: WidgetComponentProps<TierGridWidgetProps>) {
  const [value, setValue] = useState<TierGridPlacement | undefined>(undefined);
  const [note, setNote] = useState("");
  const zones = props.rows.flatMap((row) => props.cols.map((col) => cellKey(row, col)));

  const allPlaced = (next: TierGridPlacement): boolean => {
    const placed = new Set(
      Object.values(next).flatMap((cells) => Object.values(cells).flat()),
    );
    return props.items.every((item) => placed.has(item));
  };

  const change = (zonesNow: Record<string, string[]>) => {
    const next = fromZones(zonesNow);
    setValue(next);
    control.setState({ placement: next });
    control.emit("change", next);
    // Without a notes box the placement is the answer as soon as the
    // last item lands.
    if (!hasNote(props) && allPlaced(next)) {
      control.complete(next);
    }
  };

  return (
    <QuestionShell>
      <QuestionHeader prompt={props.prompt} hint={props.hint} />
      <PlacementEditor
        zones={zones}
        items={props.items}
        value={toZones(value)}
        onChange={change}
      >
        {(ui) => (
          <div className="space-y-2">
            {props.colLabel !== undefined && (
              <div className="text-xs font-semibold uppercase tracking-wide text-[var(--color-muted-foreground)]">
                {props.colLabel} →
              </div>
            )}
            <div className="overflow-x-auto">
              <table className="w-full border-separate border-spacing-1 text-sm">
                <thead>
                  <tr>
                    <th className="w-14 min-w-14" />
                    {props.cols.map((col) => (
                      <th
                        key={col}
                        className="min-w-28 px-2 py-1 text-center text-xs font-semibold text-[var(--color-muted-foreground)]"
                      >
                        {col}
                      </th>
                    ))}
                  </tr>
                </thead>
                <tbody>
                  {props.rows.map((row, i) => (
                    <tr key={row}>
                      <th className="align-top">
                        <div className="overflow-hidden rounded-lg">
                          <TierLabelCell label={row} index={i} />
                        </div>
                      </th>
                      {props.cols.map((col) => (
                        <td
                          key={col}
                          className="rounded-lg border border-[var(--color-border)] bg-[var(--color-surface)] align-top"
                        >
                          {ui.zone(cellKey(row, col))}
                        </td>
                      ))}
                    </tr>
                  ))}
                </tbody>
              </table>
            </div>
            {props.rowLabel !== undefined && (
              <div className="text-xs font-semibold uppercase tracking-wide text-[var(--color-muted-foreground)]">
                {props.rowLabel} ↓
              </div>
            )}
            {/* The pool of items not placed yet. */}
            <div className="flex overflow-hidden rounded-lg border border-dashed border-[var(--color-border)] bg-[var(--color-surface-muted)]">
              <div className="grid w-14 shrink-0 place-items-center p-2 text-center text-xs font-semibold break-words text-[var(--color-muted-foreground)]">
                To place
              </div>
              {ui.pool()}
            </div>
            <p className="text-[11px] text-[var(--color-muted-foreground)]">
              Drag every item into a cell — or tap an item, then tap where
              it goes.
            </p>
          </div>
        )}
      </PlacementEditor>
      {hasNote(props) && (
        <>
          <NoteBox
            placeholder={props.note ?? ""}
            value={note}
            onChange={setNote}
          />
          <QuestionFooter
            skip={props.skip}
            onSkip={() => control.complete(null)}
            submit="Continue"
            submitDisabled={!value || !allPlaced(value)}
            onSubmit={() => {
              if (value) {
                control.complete(wrapAnswer(props, value, note.trim()));
              }
            }}
          />
        </>
      )}
      {!hasNote(props) && (
        <QuestionFooter skip={props.skip} onSkip={() => control.complete(null)} />
      )}
    </QuestionShell>
  );
}
