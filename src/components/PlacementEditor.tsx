/**
 * PlacementEditor — the machinery for moving chips into labelled drop
 * zones, or back into the unplaced pool. The shared core of the tier list
 * and the tier grid (and anything else that sorts items into named
 * places): pointer drag (mouse and touch — press, drag, release; the zone
 * highlights and the item lands between the chips it is dropped between)
 * or taps (tap an item to pick it up, then tap where it goes).
 *
 * The value is a plain map of zone id → items (left→right inside a zone,
 * only non-empty zones present). Items in no zone sit in the pool; the
 * pool's own order is never part of the value.
 *
 * The editor owns the state and the pointer bookkeeping; the caller lays
 * the zones out through the `children` render prop.
 */

import { useRef, useState, type ReactNode } from "react";

/** The pool's zone id — a real label can never contain NUL. */
const POOL = "\u0000pool";

export interface PlacementUi {
  /** A drop zone holding the chips placed in zone `zoneId`. */
  zone: (zoneId: string) => ReactNode;
  /** The pool of unplaced items. */
  pool: () => ReactNode;
}

interface Props {
  /** Every placeable zone's id. */
  zones: string[];
  /** Every placeable item (unique labels). */
  items: string[];
  value: Record<string, string[]> | undefined;
  onChange: (next: Record<string, string[]>) => void;
  children: (ui: PlacementUi) => ReactNode;
}

export function PlacementEditor({ zones, items, value, onChange, children }: Props) {
  /** Active pointer drag: the chip being moved + ghost position. */
  const [drag, setDrag] = useState<{ item: string; x: number; y: number } | null>(null);
  /** Current drop target while dragging. */
  const [over, setOver] = useState<string | null>(null);
  /** Tap-mode: an item picked up by tapping, awaiting a placement tap. */
  const [picked, setPicked] = useState<string | null>(null);

  /** In-flight pointer bookkeeping (kept out of state: no re-renders until
   *  the drag actually starts). */
  const dragRef = useRef<{
    item: string;
    startX: number;
    startY: number;
    active: boolean;
  } | null>(null);
  const zoneEls = useRef<Map<string, HTMLDivElement>>(new Map());
  /** Ignore the click a drag's pointerup synthesizes. */
  const suppressClickUntil = useRef(0);

  const placement = value ?? {};
  const placed = new Set(Object.values(placement).flat());
  const pool = items.filter((i) => !placed.has(i));

  const listIn = (zoneId: string): string[] =>
    zoneId === POOL ? pool : (placement[zoneId] ?? []);

  /** Write a move: `item` out of wherever it sits, into `zone` at `index`. */
  const commitMove = (item: string, zoneId: string, index?: number) => {
    const next: Record<string, string[]> = {};
    for (const [zone, list] of Object.entries(placement)) {
      // A zone or item that has since been removed (`w.set`) is not carried
      // over by this write.
      if (!zones.includes(zone)) continue;
      const rest = list.filter((i) => i !== item && items.includes(i));
      if (rest.length > 0) next[zone] = rest;
    }
    if (zoneId !== POOL) {
      const list = next[zoneId] ?? [];
      const at = Math.max(0, Math.min(index ?? list.length, list.length));
      list.splice(at, 0, item);
      next[zoneId] = list;
    }
    // Pool drops: index ignored — unplaced order isn't part of the value.
    onChange(next);
  };

  /** Which zone sits under (x, y), and between which chips (left→right). */
  const hitTest = (x: number, y: number, dragItem: string) => {
    for (const [key, el] of zoneEls.current) {
      const rect = el.getBoundingClientRect();
      if (x < rect.left || x > rect.right || y < rect.top || y > rect.bottom) {
        continue;
      }
      const chips = Array.from(el.querySelectorAll<HTMLElement>("[data-chip]"));
      let index = 0;
      for (const chipEl of chips) {
        if (chipEl.dataset.chip === dragItem) continue;
        const r = chipEl.getBoundingClientRect();
        if (x > r.left + r.width / 2) index++;
      }
      return { zone: key, index };
    }
    return null;
  };

  const onChipPointerDown = (e: React.PointerEvent<HTMLDivElement>, item: string) => {
    if (e.pointerType === "mouse" && e.button !== 0) return;
    dragRef.current = { item, startX: e.clientX, startY: e.clientY, active: false };
    e.currentTarget.setPointerCapture(e.pointerId);
    e.preventDefault();
  };

  const onChipPointerMove = (e: React.PointerEvent<HTMLDivElement>) => {
    const d = dragRef.current;
    if (!d) return;
    if (!d.active) {
      if (Math.hypot(e.clientX - d.startX, e.clientY - d.startY) < 6) return;
      d.active = true;
      setPicked(null); // a real drag cancels tap-mode
    }
    setDrag({ item: d.item, x: e.clientX, y: e.clientY });
    setOver(hitTest(e.clientX, e.clientY, d.item)?.zone ?? null);
  };

  const onChipPointerEnd = (e: React.PointerEvent<HTMLDivElement>) => {
    const d = dragRef.current;
    dragRef.current = null;
    if (!d) return;
    if (!d.active) return; // plain tap → handled by onClick
    const target = hitTest(e.clientX, e.clientY, d.item);
    if (target) commitMove(d.item, target.zone, target.index);
    suppressClickUntil.current = Date.now() + 250;
    setDrag(null);
    setOver(null);
  };

  const onChipClick = (item: string, zoneId: string) => {
    if (Date.now() < suppressClickUntil.current) return;
    if (picked === item) {
      setPicked(null);
    } else if (picked && picked !== item) {
      // Place the picked item before the tapped chip.
      const neighbors = listIn(zoneId).filter((i) => i !== picked);
      const at = neighbors.indexOf(item);
      commitMove(picked, zoneId, at < 0 ? neighbors.length : at);
      setPicked(null);
    } else {
      setPicked(item);
    }
  };

  const onZoneClick = (zoneId: string) => {
    if (!picked || Date.now() < suppressClickUntil.current) return;
    commitMove(picked, zoneId);
    setPicked(null);
  };

  const chip = (item: string, zoneId: string) => (
    <div
      key={item}
      data-chip={item}
      draggable={false}
      onPointerDown={(e) => onChipPointerDown(e, item)}
      onPointerMove={onChipPointerMove}
      onPointerUp={onChipPointerEnd}
      onPointerCancel={onChipPointerEnd}
      onClick={(e) => {
        e.stopPropagation();
        onChipClick(item, zoneId);
      }}
      className={[
        "cursor-grab touch-none select-none rounded-md border bg-[var(--color-surface)] px-2.5 py-1 text-sm shadow-sm active:cursor-grabbing",
        drag?.item === item ? "opacity-30" : "",
        picked === item
          ? "border-[var(--color-pink-400)] ring-2 ring-[var(--color-pink-300)]"
          : "border-[var(--color-border)]",
      ]
        .filter(Boolean)
        .join(" ")}
    >
      {item}
    </div>
  );

  const dropZone = (zoneId: string, emptyText: string) => (
    <div
      ref={(el) => {
        if (el) zoneEls.current.set(zoneId, el);
        else zoneEls.current.delete(zoneId);
      }}
      onClick={() => onZoneClick(zoneId)}
      className={[
        "flex min-h-12 flex-1 flex-wrap content-start items-center gap-1.5 p-1.5 transition-colors",
        over === zoneId
          ? "bg-[var(--color-pink-50)] ring-1 ring-inset ring-[var(--color-pink-300)]"
          : "",
      ]
        .filter(Boolean)
        .join(" ")}
    >
      {listIn(zoneId).map((item) => chip(item, zoneId))}
      {listIn(zoneId).length === 0 && (
        <span className="px-1 text-xs text-[var(--color-muted-foreground)]">
          {emptyText}
        </span>
      )}
    </div>
  );

  return (
    <>
      {children({
        zone: (zoneId) => dropZone(zoneId, "Drop here"),
        pool: () => dropZone(POOL, "Nothing left to place"),
      })}

      {/* The chip under the pointer while dragging. */}
      {drag && (
        <div
          className="pointer-events-none fixed z-50 -translate-x-1/2 -translate-y-1/2 rounded-md border border-[var(--color-pink-400)] bg-[var(--color-surface)] px-2.5 py-1 text-sm shadow-lg"
          style={{ left: drag.x, top: drag.y }}
        >
          {drag.item}
        </div>
      )}
    </>
  );
}
