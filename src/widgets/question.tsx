/**
 * Shared pieces of the question widgets — `buttons`, `input`, `tierlist`,
 * `multiselect`, `rating`, `ranking`, `tiergrid`, `boolgrid`: how a script
 * asks the user through the Stage.
 *
 * They share three optional props (validated by the Rust runtime):
 *
 * - `hint`  — a line under the prompt.
 * - `skip`  — the label of a Skip button. Pressing it completes the widget
 *   with `null`, so `await w.done` tells "skipped" from an answer.
 * - `note`  — the placeholder of a notes box under the answer. With it the
 *   done value is `{ answer, note }` instead of the bare answer, and a
 *   widget that would otherwise complete on its own (`buttons`, `tierlist`,
 *   `rating`) grows a Continue button.
 */

import type { ReactNode } from "react";
import { Button } from "@/components/ui/button";
import { Textarea } from "@/components/ui/textarea";

/** The optional keys every question widget shares. */
export interface QuestionProps {
  prompt?: string;
  hint?: string;
  skip?: string;
  note?: string;
}

/** A question widget's card: a self-sizing block with the usual frame. */
export function QuestionShell({ children }: { children: ReactNode }) {
  return (
    <div className="flex h-full flex-col gap-3 overflow-y-auto rounded-xl border border-[var(--color-border)] bg-[var(--color-background)] p-4">
      {children}
    </div>
  );
}

/** The prompt above a question, with its hint underneath. */
export function QuestionHeader({
  prompt,
  hint,
}: Pick<QuestionProps, "prompt" | "hint">) {
  if (prompt === undefined && hint === undefined) return null;
  return (
    <div className="space-y-1">
      {prompt !== undefined && (
        <div className="text-sm font-medium">{prompt}</div>
      )}
      {hint !== undefined && (
        <div className="text-xs text-[var(--color-muted-foreground)]">
          {hint}
        </div>
      )}
    </div>
  );
}

/** Whether the widget has a notes box (its done value is wrapped). */
export function hasNote(props: QuestionProps): boolean {
  return props.note !== undefined;
}

/** The done value: `{ answer, note }` with a notes box, else the answer. */
export function wrapAnswer(
  props: QuestionProps,
  answer: unknown,
  note: string,
): unknown {
  return hasNote(props) ? { answer, note } : answer;
}

/** The notes box under an answer (only rendered when `note` is set). */
export function NoteBox({
  placeholder,
  value,
  onChange,
}: {
  placeholder: string;
  value: string;
  onChange: (text: string) => void;
}) {
  return (
    <Textarea
      value={value}
      placeholder={placeholder}
      onChange={(e) => onChange(e.target.value)}
      aria-label={placeholder}
      className="min-h-16 resize-y text-sm"
    />
  );
}

/**
 * The bottom row: a Skip link on the left (when offered), the submit
 * button on the right. A widget with neither renders nothing.
 */
export function QuestionFooter({
  skip,
  onSkip,
  submit,
  onSubmit,
  submitDisabled = false,
}: {
  skip?: string;
  onSkip?: () => void;
  /** Omit for a widget that completes on its own and has no notes box. */
  submit?: string;
  onSubmit?: () => void;
  submitDisabled?: boolean;
}) {
  if (skip === undefined && submit === undefined) return null;
  return (
    <div className="mt-auto flex items-center justify-between gap-2 pt-1">
      <div>
        {skip !== undefined && (
          <Button variant="ghost" size="sm" className="text-[var(--color-muted-foreground)]" onClick={onSkip}>
            {skip}
          </Button>
        )}
      </div>
      {submit !== undefined && (
        <Button onClick={onSubmit} disabled={submitDisabled}>
          {submit}
        </Button>
      )}
    </div>
  );
}
