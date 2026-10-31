/**
 * `stack` — z-ordered overlay composition for the flow Stage.
 *
 * The stage itself is a vertical flow of self-sizing blocks; the stack is
 * the one widget that overlays: its children are absolutely positioned
 * inside its box, in child order (later children paint on top).
 *
 *   { type: "stack", minH?: px, gap?: px,
 *     children: [{ place, widget: { type, …props } }, …] }
 *
 * `place` is one of the string anchors (`fill` stretches the child to the
 * stack's box, the others anchor it to an edge/corner) or an
 * `{ align, inset, pad }` object for custom placement. `gap` is the
 * default edge spacing for string anchors; `inset` speaks for itself on
 * object places. Stack height = max(`minH`, the tallest non-fill child) —
 * measured, because absolutely-positioned children contribute no height.
 *
 * The stack is VISUAL COMPOSITION ONLY: children get no script surface
 * (no `w.done`, no events, no state pushes reach the script), and a child
 * `id` is a React key, not a stage address. Scripts talk to widgets by
 * showing them at the top level.
 *
 * Props arrive Rust-validated and normalized (`js/widgets.rs`): every
 * object place already carries full `{ t, r, b, l }` inset/pad boxes.
 */

import {
  useEffect,
  useRef,
  useState,
  type CSSProperties,
  type ReactNode,
} from "react";
import {
  getWidgetType,
  type WidgetComponentProps,
  type WidgetControl,
} from "@/widgets/registry";

// ── Props (validated shape) ─────────────────────────────────────────────────

/** Full per-side box after Rust normalization. */
interface EdgeBox {
  t: number;
  r: number;
  b: number;
  l: number;
}

type StringPlace =
  | "fill"
  | "center"
  | "top"
  | "bottom"
  | "left"
  | "right"
  | "topLeft"
  | "topRight"
  | "bottomLeft"
  | "bottomRight";

/** Object placement: alignment on both axes (default center) + edge boxes. */
interface ObjectPlace {
  align?: "start" | "center" | "end";
  inset: EdgeBox;
  pad: EdgeBox;
}

export type StackPlace = StringPlace | ObjectPlace;

export interface StackChildSpec {
  place?: StringPlace | Partial<ObjectPlace>;
  widget: { type: string; id?: string } & Record<string, unknown>;
}

export interface StackWidgetProps {
  children: StackChildSpec[];
  minH: number;
  gap: number;
}

// ── Placement ───────────────────────────────────────────────────────────────

interface PlacedStyle {
  style: CSSProperties;
  /** `fill` children stretch to the wrapper; others keep intrinsic size. */
  stretch: boolean;
}

const px = (v: number) => `${v}px`;

/** The `gap` prop as an edge box (default spacing for string anchors). */
function gapBox(gap: number): EdgeBox {
  return { t: gap, r: gap, b: gap, l: gap };
}

function alignFlex(align: "start" | "center" | "end"): CSSProperties {
  // justify = main (horizontal) axis, align = cross (vertical) axis.
  if (align === "start") return { justifyContent: "flex-start", alignItems: "flex-start" };
  if (align === "end") return { justifyContent: "flex-end", alignItems: "flex-end" };
  return { justifyContent: "center", alignItems: "center" };
}

/** Normalize a possibly-scalar box into full `{ t, r, b, l }`. */
function toBox(v: number | Partial<EdgeBox> | undefined): EdgeBox {
  if (typeof v === "number") return { t: v, r: v, b: v, l: v };
  return { t: 0, r: 0, b: 0, l: 0, ...v };
}

/** CSS for one child wrapper, from its `place` + the stack's `gap`. */
function placeStyle(place: StackChildSpec["place"], gap: number): PlacedStyle {
  if (place === undefined) {
    // The validator defaults absent places to "center"; this is the
    // defensive fallback for hand-built records.
    return placeStyle("center", gap);
  }
  if (typeof place === "string") {
    const inset = gapBox(gap);
    const { t, r, b, l } = inset;
    switch (place) {
      case "fill":
        return {
          style: { position: "absolute", top: px(t), right: px(r), bottom: px(b), left: px(l) },
          stretch: true,
        };
      case "center":
        return {
          style: {
            position: "absolute", top: px(t), right: px(r), bottom: px(b), left: px(l),
            display: "flex", justifyContent: "center", alignItems: "center",
          },
          stretch: false,
        };
      case "top":
        return {
          style: {
            position: "absolute", top: px(t), left: px(l), right: px(r),
            display: "flex", justifyContent: "center", alignItems: "flex-start",
          },
          stretch: false,
        };
      case "bottom":
        return {
          style: {
            position: "absolute", bottom: px(b), left: px(l), right: px(r),
            display: "flex", justifyContent: "center", alignItems: "flex-end",
          },
          stretch: false,
        };
      case "left":
        return {
          style: {
            position: "absolute", left: px(l), top: px(t), bottom: px(b),
            display: "flex", justifyContent: "flex-start", alignItems: "center",
          },
          stretch: false,
        };
      case "right":
        return {
          style: {
            position: "absolute", right: px(r), top: px(t), bottom: px(b),
            display: "flex", justifyContent: "flex-end", alignItems: "center",
          },
          stretch: false,
        };
      default: {
        // Corners: shrink-to-fit at the named corner.
        const corner: CSSProperties =
          place === "topLeft" ? { top: px(t), left: px(l) }
            : place === "topRight" ? { top: px(t), right: px(r) }
              : place === "bottomLeft" ? { bottom: px(b), left: px(l) }
                : { bottom: px(b), right: px(r) };
        const main = place.startsWith("top") ? "flex-start" : "flex-end";
        const cross = place.endsWith("Left") ? "flex-start" : "flex-end";
        return {
          style: {
            position: "absolute", ...corner,
            display: "flex", justifyContent: cross, alignItems: main,
          },
          stretch: false,
        };
      }
    }
  }

  // Object place: a box-spanning flex wrapper aligned on both axes.
  const inset = toBox(place.inset);
  const pad = toBox(place.pad);
  return {
    style: {
      position: "absolute",
      top: px(inset.t), right: px(inset.r), bottom: px(inset.b), left: px(inset.l),
      padding: `${px(pad.t)} ${px(pad.r)} ${px(pad.b)} ${px(pad.l)}`,
      display: "flex",
      ...alignFlex(place.align ?? "center"),
    },
    stretch: false,
  };
}

// ── Widget ──────────────────────────────────────────────────────────────────

/** A no-script-surface control for stack children: state pushes, events,
 * and completion go nowhere; only audio observation passes through (a
 * beatmeter child may sync to the run's audio). `id` is the child's React
 * key (never a stage address) so child-side bookkeeping keyed on the id
 * (the voice saver registry) still can't collide. */
function childControl(id: string, observe: WidgetControl["observeAudio"]): WidgetControl {
  return {
    id,
    setState: () => undefined,
    complete: () => undefined,
    emit: () => undefined,
    observeAudio: observe,
  };
}

export function StackWidget({
  props,
  control,
}: WidgetComponentProps<StackWidgetProps>) {
  /**
   * Measured height of the tallest non-fill child (absolutely-positioned
   * children contribute no height, so the stack sizes itself from
   * observations). 0 before the first observation — `minH` floors it.
   */
  const [measured, setMeasured] = useState(0);
  const refs = useRef(new Map<number, HTMLDivElement | null>());

  // Re-observe after every render (children may arrive/change via `w.set`).
  useEffect(() => {
    const ro = new ResizeObserver(() => {
      let max = 0;
      for (const el of refs.current.values()) {
        // Measure the child widget, not the wrapper — anchored wrappers
        // span the whole stack box and would feed back into the height.
        const child = el?.firstElementChild as HTMLElement | null;
        if (child) max = Math.max(max, child.offsetHeight);
      }
      setMeasured(max);
    });
    for (const el of refs.current.values()) {
      if (el) {
        ro.observe(el);
        const child = el.firstElementChild as HTMLElement | null;
        if (child) ro.observe(child);
      }
    }
    return () => ro.disconnect();
  });

  const height = Math.max(props.minH, measured);

  return (
    <div
      className="relative w-full overflow-hidden rounded-xl border border-[var(--color-border)] bg-[var(--color-background)]"
      style={{ height: height > 0 ? height : undefined }}
    >
      {props.children.map((child, i) => {
        const { style, stretch } = placeStyle(child.place, props.gap);
        const widgetType = getWidgetType(child.widget.type);
        const Widget = widgetType?.component;
        const key = typeof child.widget.id === "string" && child.widget.id !== ""
          ? child.widget.id
          : i;
        const inner: ReactNode = Widget ? (
          <Widget
            key={key}
            props={child.widget as never}
            control={childControl(typeof child.widget.id === "string" ? child.widget.id : "", control.observeAudio)}
          />
        ) : (
          <div className="grid h-full place-items-center p-3 text-xs text-[var(--color-danger)]">
            unknown widget type "{child.widget.type}"
          </div>
        );
        return (
          <div
            key={key}
            ref={(el) => {
              refs.current.set(i, el);
            }}
            className={stretch ? "[&>*]:h-full [&>*]:w-full" : undefined}
            style={style}
          >
            {inner}
          </div>
        );
      })}
    </div>
  );
}
