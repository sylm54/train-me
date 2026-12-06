/**
 * `input` — free text: the open question.
 *
 * Props: `submit` (the button text, required), optional `prompt` (the
 * question above the field), `label` (a small caption), `placeholder`,
 * `multiline` (default false — a one-line Input; true renders a
 * Textarea), and the shared question keys (`hint`, `skip`, `note` — see
 * `question.tsx`). Every keystroke emits `change` with the draft and
 * mirrors it into `w.state.text`. Submitting (button click, or Enter in
 * the one-line field) completes the widget — `await w.done` resolves to
 * the submitted text, or `{ answer, note }` with a notes box.
 */

import { useState } from "react";
import { Input } from "@/components/ui/input";
import { Textarea } from "@/components/ui/textarea";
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

export interface InputWidgetProps extends QuestionProps {
  submit: string;
  label?: string;
  placeholder?: string;
  multiline?: boolean;
}

export function InputWidget({
  props,
  control,
}: WidgetComponentProps<InputWidgetProps>) {
  const [draft, setDraft] = useState("");
  const [note, setNote] = useState("");

  const change = (text: string) => {
    setDraft(text);
    control.setState({ text });
    control.emit("change", text);
  };

  const submit = () => control.complete(wrapAnswer(props, draft, note.trim()));

  return (
    <QuestionShell>
      <QuestionHeader prompt={props.prompt} hint={props.hint} />
      {props.label !== undefined && (
        <h2 className="text-xs font-semibold uppercase tracking-wide text-[var(--color-muted-foreground)]">
          {props.label}
        </h2>
      )}
      {props.multiline ? (
        <Textarea
          value={draft}
          placeholder={props.placeholder}
          onChange={(e) => change(e.target.value)}
          className="min-h-24 flex-1 resize-y text-sm"
        />
      ) : (
        <Input
          value={draft}
          placeholder={props.placeholder}
          onChange={(e) => change(e.target.value)}
          onKeyDown={(e) => {
            if (e.key === "Enter") {
              e.preventDefault();
              submit();
            }
          }}
        />
      )}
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
        onSubmit={submit}
      />
    </QuestionShell>
  );
}
