/**
 * The Stage — the session's widget surface.
 *
 * A dumb renderer now: it subscribes to the run's `RunRenderer` store
 * (fed by `tm-widget-op` events / `tm_attach_run`) and renders the
 * validated records in creation order. Widget components report back
 * through the `tm_widget_*` invokes (their `WidgetControl`), and a
 * crashing widget is still caught per-item so one bad card can never
 * blank the session.
 *
 * Placement keeps the 6×6 grid the existing widget types were authored
 * against (`area` presets/rects + `z`); the flow-layout Stage lands with
 * the layout work area.
 */

import {
  Component,
  useMemo,
  useSyncExternalStore,
  type CSSProperties,
  type ReactNode,
} from "react";
import { invoke } from "@tauri-apps/api/core";
import { cn } from "@/lib/utils";
import { getRunAudio } from "@/lib/runtime/scriptHandle";
import { getRunRenderer, type RunRenderer, type WidgetRecord } from "@/lib/runtime/runRenderer";
import {
  getWidgetType,
  type Area,
  type AreaPreset,
  type AreaRect,
  type WidgetControl,
} from "@/widgets/registry";

/** Preset rectangles on the 6×6 grid (col/row are 1-based lines). */
const AREA_PRESET_RECTS: Record<AreaPreset, Required<AreaRect>> = {
  full: { col: 1, row: 1, cols: 6, rows: 6 },
  top: { col: 1, row: 1, cols: 6, rows: 2 },
  bottom: { col: 1, row: 5, cols: 6, rows: 2 },
  center: { col: 2, row: 3, cols: 4, rows: 2 },
  left: { col: 1, row: 1, cols: 2, rows: 6 },
  right: { col: 5, row: 1, cols: 2, rows: 6 },
};

const GRID_TRACKS: CSSProperties = {
  gridTemplateColumns: "repeat(6, minmax(0, 1fr))",
  gridTemplateRows: "repeat(6, minmax(0, 1fr))",
  // Explicit placements beyond row 6 still get usable tracks.
  gridAutoRows: "minmax(0, 1fr)",
};

function placementStyle(record: WidgetRecord): CSSProperties {
  const area: Area =
    typeof record.props.area === "string" ||
    (typeof record.props.area === "object" && record.props.area !== null)
      ? (record.props.area as Area)
      : "center";
  const rect: Required<AreaRect> =
    typeof area === "string"
      ? AREA_PRESET_RECTS[area]
      : { cols: 1, rows: 1, ...area };
  const z = typeof record.props.z === "number" ? record.props.z : 0;
  return {
    gridColumn: `${rect.col} / span ${rect.cols}`,
    gridRow: `${rect.row} / span ${rect.rows}`,
    zIndex: z,
  };
}

interface StageProps {
  /** The run to render (`null` before it starts). */
  runId: string | null;
  className?: string;
}

const noopSubscribe = () => () => undefined;

export function Stage({ runId, className }: StageProps) {
  const renderer = useMemo(() => (runId ? getRunRenderer(runId) : null), [runId]);
  useSyncExternalStore(
    renderer?.subscribe ?? noopSubscribe,
    renderer?.getVersion ?? (() => 0),
  );
  const records = renderer?.getAll() ?? [];

  return (
    <div className={cn("relative min-h-0 min-w-0", className)}>
      {records.length === 0 || !renderer ? (
        <div className="absolute inset-0 grid place-items-center rounded-xl border border-dashed border-[var(--color-border)]">
          <span className="text-xs uppercase tracking-wide text-[var(--color-muted-foreground)]">
            Stage
          </span>
        </div>
      ) : (
        <div className="grid h-full" style={GRID_TRACKS}>
          {records.map((record) => (
            <WidgetFrame key={record.id} record={record} renderer={renderer} />
          ))}
        </div>
      )}
    </div>
  );
}

function WidgetFrame({
  record,
  renderer,
}: {
  record: WidgetRecord;
  renderer: RunRenderer;
}) {
  const runId = renderer.runId;
  const widgetType = getWidgetType(record.type);
  // Stable for the widget's lifetime, so component effects keyed on
  // `control` (like text's complete-on-mount) fire exactly once.
  const control = useMemo<WidgetControl>(
    () => ({
      id: record.id,
      setState: (patch) => {
        void invoke("tm_widget_state", {
          runId,
          widgetId: record.id,
          state: patch,
        }).catch(() => undefined);
      },
      complete: (value) => {
        void invoke("tm_widget_done", {
          runId,
          widgetId: record.id,
          value: value ?? null,
        }).catch(() => undefined);
      },
      emit: (name, payload) => {
        void invoke("tm_widget_event", {
          runId,
          widgetId: record.id,
          event: name,
          payload: payload ?? null,
        }).catch(() => undefined);
      },
      observeAudio: (id, cb) => getRunAudio(runId).observe(id, cb),
    }),
    [runId, record.id],
  );
  const Widget = widgetType?.component;

  return (
    <div className="relative min-h-0 min-w-0" style={placementStyle(record)}>
      {Widget ? (
        <WidgetErrorBoundary id={record.id}>
          <Widget props={record.props as never} control={control} />
        </WidgetErrorBoundary>
      ) : (
        <div className="grid h-full place-items-center rounded-xl border border-[var(--color-danger)] p-3 text-xs text-[var(--color-danger)]">
          unknown widget type "{record.type}"
        </div>
      )}
    </div>
  );
}

/** A throwing widget degrades to an error card, not a dead session. */
class WidgetErrorBoundary extends Component<
  { id: string; children: ReactNode },
  { error: Error | null }
> {
  state: { error: Error | null } = { error: null };

  static getDerivedStateFromError(error: Error) {
    return { error };
  }

  render() {
    if (this.state.error) {
      return (
        <div className="grid h-full place-items-center overflow-y-auto rounded-xl border border-[var(--color-danger)] p-3 text-xs text-[var(--color-danger)]">
          widget "{this.props.id}" crashed: {this.state.error.message}
        </div>
      );
    }
    return this.props.children;
  }
}
