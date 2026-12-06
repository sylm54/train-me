/**
 * `ranking` — put things in order, best first: the ranking question.
 *
 * Props: `items` (≥2), `initial` (the opening order — the items as given,
 * or a permutation of them), `submit` (default "Continue"), `prompt`, and
 * the shared question keys (`hint`, `skip`, `note` — see `question.tsx`).
 * Each row has up / down buttons; every move emits `change` with the
 * order and mirrors it into `w.state.order`. Continue completes the
 * widget — `await w.done` resolves to the items in order (first = best),
 * or `{ answer, note }` with a notes box.
 */

import { useState } from "react";
import { ChevronDown, ChevronUp } from "lucide-react";
import { Button } from "@/components/ui/button";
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

export interface RankingWidgetProps extends QuestionProps {
  items: string[];
  /** Normalized by validation: the items, or the given permutation. */
  initial: string[];
  submit: string;
}

export function RankingWidget({
  props,
  control,
}: WidgetComponentProps<RankingWidgetProps>) {
  const [order, setOrder] = useState<string[]>(props.initial);
  const [note, setNote] = useState("");

  const move = (index: number, by: -1 | 1) => {
    const to = index + by;
    if (to < 0 || to >= order.length) return;
    const next = [...order];
    [next[index], next[to]] = [next[to], next[index]];
    setOrder(next);
    control.setState({ order: next });
    control.emit("change", next);
  };

  return (
    <QuestionShell>
      <QuestionHeader prompt={props.prompt} hint={props.hint} />
      <ol className="space-y-1.5">
        {order.map((item, i) => (
          <li
            key={item}
            className="flex items-center gap-2 rounded-lg border border-[var(--color-border)] bg-[var(--color-surface)] p-1.5 pl-3 text-sm"
          >
            <span className="w-5 shrink-0 text-center font-semibold tabular-nums text-[var(--color-muted-foreground)]">
              {i + 1}
            </span>
            <span className="min-w-0 flex-1 truncate">{item}</span>
            <Button
              variant="ghost"
              size="icon-sm"
              aria-label={`Move ${item} up`}
              disabled={i === 0}
              onClick={() => move(i, -1)}
            >
              <ChevronUp />
            </Button>
            <Button
              variant="ghost"
              size="icon-sm"
              aria-label={`Move ${item} down`}
              disabled={i === order.length - 1}
              onClick={() => move(i, 1)}
            >
              <ChevronDown />
            </Button>
          </li>
        ))}
      </ol>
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
        onSubmit={() =>
          control.complete(wrapAnswer(props, order, note.trim()))
        }
      />
    </QuestionShell>
  );
}
