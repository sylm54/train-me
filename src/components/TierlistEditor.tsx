/**
 * Editor for tier placements — the standard tierlist layout: one row per
 * tier with the label cell on the left, the unsorted items pooled at the
 * bottom. Shared by the `tierlist` widget and the chat rendering of
 * tierlist answers.
 *
 * Items move by drag or by taps (see PlacementEditor, which does the
 * work). Within a tier, left→right order is the ranking; the pool's order
 * isn't part of the value.
 *
 * The value is a plain `{tier: [items…]}` map (only non-empty tiers).
 */

import { PlacementEditor } from "@/components/PlacementEditor";
import type { TierlistPlacement } from "@/lib/types";

interface Props {
  /** Tier rows, top→bottom (best first). */
  tiers: string[];
  /** All items to place. */
  items: string[];
  value: TierlistPlacement | undefined;
  onChange: (v: TierlistPlacement) => void;
}

/** Classic tierlist row colors (background, text), cycled by row index. */
const TIER_COLORS: [string, string][] = [
  ["#ff7f7f", "#5c1414"],
  ["#ffbf7f", "#5c3414"],
  ["#ffef7f", "#5c5214"],
  ["#bfff7f", "#2f5c14"],
  ["#7fff9f", "#145c2a"],
  ["#7fffff", "#145c5c"],
  ["#7fbfff", "#143a5c"],
  ["#a37fff", "#2e145c"],
  ["#ff7fd4", "#5c1447"],
];

/** The tier label cell: the classic colored block, sized to its text. */
export function TierLabelCell({
  label,
  index,
}: {
  label: string;
  index: number;
}) {
  const [bg, fg] = TIER_COLORS[index % TIER_COLORS.length];
  return (
    <div
      className="grid w-14 shrink-0 place-items-center p-2 text-center text-sm font-bold break-words"
      style={{ backgroundColor: bg, color: fg }}
    >
      {label}
    </div>
  );
}

export function TierlistEditor({ tiers, items, value, onChange }: Props) {
  return (
    <PlacementEditor zones={tiers} items={items} value={value} onChange={onChange}>
      {(ui) => (
        <div className="space-y-2">
          {tiers.map((tier, i) => (
            <div
              key={tier}
              className="flex overflow-hidden rounded-lg border border-[var(--color-border)] bg-[var(--color-surface)]"
            >
              <TierLabelCell label={tier} index={i} />
              {ui.zone(tier)}
            </div>
          ))}

          {/* Unsorted pool — the standard tierlist's bottom row. */}
          <div className="flex overflow-hidden rounded-lg border border-dashed border-[var(--color-border)] bg-[var(--color-surface-muted)]">
            <div className="grid w-14 shrink-0 place-items-center p-2 text-center text-xs font-semibold break-words text-[var(--color-muted-foreground)]">
              Unsorted
            </div>
            {ui.pool()}
          </div>

          <p className="text-[11px] text-[var(--color-muted-foreground)]">
            Drag every item into a tier — or tap an item, then tap where it
            goes. Left to right within a tier is your ranking.
          </p>
        </div>
      )}
    </PlacementEditor>
  );
}
