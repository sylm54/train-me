/**
 * `tierlist` — the classic tier-sorter as a question widget.
 *
 * Props: `tiers` (≥2 labels, top→bottom, best first), `items` (≥2 to
 * place), optional `prompt`, and the shared question keys (`hint`,
 * `skip`, `note` — see `question.tsx`). The interaction is the
 * TierlistEditor: drag a chip (or tap it, then tap a spot) into a tier row
 * or the unsorted pool; left→right order within a tier is the ranking.
 *
 * Every move mirrors the `{tier: [items]}` placement into
 * `w.state.placement` and emits `change`; when the last item lands in a
 * tier the widget completes — `await w.done` resolves to the placement
 * map (only non-empty tiers). With a `note` box a Continue button takes
 * the place of that auto-complete and the value is `{ answer, note }`.
 */

import { useState } from "react";
import { TierlistEditor } from "@/components/TierlistEditor";
import type { TierlistPlacement } from "@/lib/types";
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

export interface TierlistWidgetProps extends QuestionProps {
  tiers: string[];
  items: string[];
}

export function TierlistWidget({
  props,
  control,
}: WidgetComponentProps<TierlistWidgetProps>) {
  const [placement, setPlacement] = useState<TierlistPlacement | undefined>(
    undefined,
  );
  const [note, setNote] = useState("");

  const allPlaced = (next: TierlistPlacement): boolean => {
    const placed = new Set(Object.values(next).flat());
    return props.items.every((item) => placed.has(item));
  };

  const change = (next: TierlistPlacement) => {
    setPlacement(next);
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
      <TierlistEditor
        tiers={props.tiers}
        items={props.items}
        value={placement}
        onChange={change}
      />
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
            submitDisabled={!placement || !allPlaced(placement)}
            onSubmit={() => {
              if (placement) {
                control.complete(wrapAnswer(props, placement, note.trim()));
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
