/**
 * `multiselect` — several answers out of a list: the many-choice question.
 *
 * Props: `items` (the options), optional `min` / `max` (how many may be
 * picked — default any number), `initial` (preselected items), `submit`
 * (default "Continue"), `prompt`, and the shared question keys (`hint`,
 * `skip`, `note` — see `question.tsx`). Toggling an option emits `change`
 * with the picked labels and mirrors them into `w.state.picked`. Continue
 * completes the widget — `await w.done` resolves to the picked labels in
 * `items` order, or `{ answer, note }` with a notes box. Once `max` are
 * picked the remaining options grey out until one is dropped.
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

export interface MultiselectWidgetProps extends QuestionProps {
  items: string[];
  /** How many picks Complete requires (default 0). */
  min: number;
  /** How many picks are allowed (default: every item). */
  max: number;
  /** Preselected items, normalized by validation. */
  initial: string[];
  submit: string;
}

export function MultiselectWidget({
  props,
  control,
}: WidgetComponentProps<MultiselectWidgetProps>) {
  const [picked, setPicked] = useState<string[]>(props.initial);
  const [note, setNote] = useState("");

  const toggle = (label: string) => {
    const chosen = picked.includes(label);
    if (!chosen && picked.length >= props.max) return;
    // Keep `items` order, whatever the click order was.
    const next = props.items.filter((i) =>
      i === label ? !chosen : picked.includes(i),
    );
    setPicked(next);
    control.setState({ picked: next });
    control.emit("change", next);
  };

  const withinRange = picked.length >= props.min && picked.length <= props.max;

  return (
    <QuestionShell>
      <QuestionHeader prompt={props.prompt} hint={props.hint} />
      <div className="flex flex-wrap content-start gap-2">
        {props.items.map((label, i) => {
          const on = picked.includes(label);
          return (
            <Button
              key={`${label}-${i}`}
              variant={on ? "default" : "outline"}
              size="sm"
              aria-pressed={on}
              disabled={!on && picked.length >= props.max}
              onClick={() => toggle(label)}
            >
              {label}
            </Button>
          );
        })}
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
        submitDisabled={!withinRange}
        onSubmit={() =>
          control.complete(wrapAnswer(props, picked, note.trim()))
        }
      />
    </QuestionShell>
  );
}
