/**
 * `rating` — a number on a scale: the rating question.
 *
 * Props: optional `min` / `max` (the scale's ends — default 1 to 10),
 * `minLabel` / `maxLabel` (words under the ends), `initial`, `prompt`,
 * and the shared question keys (`hint`, `skip`, `note` — see
 * `question.tsx`). Picking emits `change` with the number and mirrors it
 * into `w.state.value`, and completes the widget — `await w.done`
 * resolves to the number. With a `note` box the pick is held until
 * Continue, and the value is `{ answer, note }`.
 */

import { useState } from "react";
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

export interface RatingWidgetProps extends QuestionProps {
  min: number;
  max: number;
  minLabel?: string;
  maxLabel?: string;
  initial?: number | null;
}

export function RatingWidget({
  props,
  control,
}: WidgetComponentProps<RatingWidgetProps>) {
  const [value, setValue] = useState<number | null>(props.initial ?? null);
  const [note, setNote] = useState("");

  const choose = (v: number) => {
    setValue(v);
    control.setState({ value: v });
    control.emit("change", v);
    // Without a notes box the pick is the answer.
    if (!hasNote(props)) control.complete(v);
  };

  const scale: number[] = [];
  for (let v = props.min; v <= props.max; v++) scale.push(v);

  return (
    <QuestionShell>
      <QuestionHeader prompt={props.prompt} hint={props.hint} />
      <div className="flex flex-wrap items-center justify-center gap-1.5">
        {scale.map((v) => (
          <Button
            key={v}
            variant={value === v ? "default" : "outline"}
            size="sm"
            aria-pressed={value === v}
            className="min-w-9 px-2 tabular-nums"
            onClick={() => choose(v)}
          >
            {v}
          </Button>
        ))}
      </div>
      {(props.minLabel !== undefined || props.maxLabel !== undefined) && (
        <div className="flex justify-between gap-4 text-xs text-[var(--color-muted-foreground)]">
          <span>{props.minLabel ?? ""}</span>
          <span>{props.maxLabel ?? ""}</span>
        </div>
      )}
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
            submitDisabled={value === null}
            onSubmit={() => {
              if (value !== null) {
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
