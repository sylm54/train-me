/**
 * The Stage — the session's widget surface.
 *
 * A dumb renderer: it subscribes to the run's `RunRenderer` store (fed by
 * `tm-widget-op` events / `tm_attach_run`) and renders the validated
 * records in creation order. Widget components report back through the
 * `tm_widget_*` invokes (their `WidgetControl`), and a crashing widget is
 * still caught per-item so one bad card can never blank the session.
 *
 * Layout is a vertical FLOW of self-sizing blocks in this scroll host:
 * `show()` appends a block (full width, content height, creation order),
 * `hide`/`w.remove` takes it down. There are no placement props — overlay
 * composition is the `stack` widget's job.
 */

import {
  Component,
  useMemo,
  useSyncExternalStore,
  type ReactNode,
} from "react";
import { invoke } from "@tauri-apps/api/core";
import { cn } from "@/lib/utils";
import { getRunAudio } from "@/lib/runtime/scriptHandle";
import { getRunRenderer, type RunRenderer, type WidgetRecord } from "@/lib/runtime/runRenderer";
import { getWidgetType, type WidgetControl } from "@/widgets/registry";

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
  const attachError = renderer?.getAttachError() ?? null;

  return (
    <div className={cn("relative min-h-0 min-w-0 overflow-y-auto", className)}>
      {records.length === 0 || !renderer ? (
        attachError ? (
          // The run is live but neither snapshot answered: say why rather
          // than sit on an empty placeholder (the renderer keeps retrying).
          <div className="grid h-full place-items-center rounded-xl border border-dashed border-[var(--color-danger)] p-4 text-center text-xs text-[var(--color-danger)]">
            <span>This run could not be loaded: {attachError}</span>
          </div>
        ) : (
          <div className="grid h-full place-items-center rounded-xl border border-dashed border-[var(--color-border)]">
            <span className="text-xs uppercase tracking-wide text-[var(--color-muted-foreground)]">
              Stage
            </span>
          </div>
        )
      ) : (
        <div className="mx-auto flex w-full max-w-2xl flex-col items-stretch gap-4">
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
    // The block: full flow width, content height (`relative` so widgets
    // like `media` can fill it with an absolutely-positioned stage).
    <div className="relative min-w-0">
      {Widget ? (
        <WidgetErrorBoundary id={record.id}>
          <Widget props={record.props as never} control={control} />
        </WidgetErrorBoundary>
      ) : (
        <div className="rounded-xl border border-[var(--color-danger)] p-3 text-xs text-[var(--color-danger)]">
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
        <div className="overflow-y-auto rounded-xl border border-[var(--color-danger)] p-3 text-xs text-[var(--color-danger)]">
          widget "{this.props.id}" crashed: {this.state.error.message}
        </div>
      );
    }
    return this.props.children;
  }
}
