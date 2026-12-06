/**
 * `buttons` — the reference choice widget: one answer out of a list.
 *
 * Props: `items` (non-empty string array), optional `prompt`, and the
 * shared question keys (`hint`, `skip`, `note` — see `question.tsx`).
 * Clicking a button emits `pick` with the label, mirrors it into
 * `w.state.picked`, and completes the widget — `await w.done` resolves to
 * the picked label. With a `note` box the pick is held until the user
 * presses Continue, and the done value is `{ answer, note }`. After
 * completion later picks keep emitting `pick`, so a script can reuse the
 * widget as a menu via `w.on("pick", …)`.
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

export interface ButtonsWidgetProps extends QuestionProps {
  items: string[];
}

export function ButtonsWidget({
  props,
  control,
}: WidgetComponentProps<ButtonsWidgetProps>) {
  const [picked, setPicked] = useState<string | null>(null);
  const [note, setNote] = useState("");

  const pick = (label: string) => {
    control.emit("pick", label);
    control.setState({ picked: label });
    // Without a notes box the pick is the answer; with one it is held
    // until the user adds their note and presses Continue.
    if (!hasNote(props)) {
      control.complete(label);
      return;
    }
    setPicked(label);
  };

  return (
    <QuestionShell>
      <QuestionHeader prompt={props.prompt} hint={props.hint} />
      <div className="grid content-start gap-2">
        {props.items.map((label, i) => (
          <Button
            key={`${label}-${i}`}
            variant={label === picked ? "default" : "outline"}
            className="w-full justify-center"
            onClick={() => pick(label)}
          >
            {label}
          </Button>
        ))}
      </div>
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
            submitDisabled={picked === null}
            onSubmit={() => {
              if (picked !== null) {
                control.complete(wrapAnswer(props, picked, note.trim()));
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
