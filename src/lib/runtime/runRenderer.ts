/**
 * The webview's per-run renderer store — the Rust runtime's widget half.
 *
 * One `RunRenderer` per live `run_id`, fed by `tm-widget-op` events
 * (add/patch/remove in per-run seq order) and seeded by the
 * `tm_attach_run` snapshot on first subscribe (late attach: session
 * open, screen navigation, program overlay). The Stage renders whatever
 * the store holds; nothing here validates — Rust validated every record
 * before it crossed.
 *
 * Widget components report back through the invoke commands
 * (`tm_widget_event` / `tm_widget_state` / `tm_widget_done`), and the
 * voice save round-trip (`tm-widget-request` → live widget saver →
 * `tm_widget_result`) is wired here so any mounted voice widget is
 * reachable by its script-facing id.
 */

import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";

/** The Stage-visible widget record (validated Rust-side; field names
 * match the runtime's `WidgetRecord`). */
export interface WidgetRecord {
  id: string;
  type: string;
  /** Validated per-type props. */
  props: Record<string, unknown>;
  /** Script-visible state snapshot (`w.state`, fed by `tm_widget_state`). */
  state: Record<string, unknown>;
}

/** One `tm-widget-op` payload. */
interface WidgetOpEvent {
  run_id: string;
  seq: number;
  op: "add" | "patch" | "remove";
  id: string;
  record?: { id: string; type: string; props: Record<string, unknown>; state: Record<string, unknown> };
}

/** `tm-run-settled` payload (superset of the design table: `lines`/
 * `balance` ride along so the session view renders its outcome screen
 * without a second invoke). */
export interface RunSettledEvent {
  run_id: string;
  ok: boolean;
  reason?: string;
  lines?: string[];
  balance?: number | null;
}

/** `tm-widget-request` payload (voice save round-trip). */
interface WidgetRequestEvent {
  run_id: string;
  widget_id: string;
  op: "save";
  name: string;
  req_id: number;
}

export class RunRenderer {
  private records = new Map<string, WidgetRecord>();
  private order: string[] = [];
  private listeners = new Set<() => void>();
  private version = 0;
  /** Highest applied seq — stale events (post-attach replays) drop. */
  private seq = 0;
  private unlisteners: UnlistenFn[] = [];
  private refCount = 0;

  constructor(readonly runId: string) {}

  /** Subscribe (useSyncExternalStore-compatible). First subscribe wires
   * the event listeners + attach snapshot. */
  subscribe = (listener: () => void): (() => void) => {
    this.refCount++;
    this.wire();
    this.listeners.add(listener);
    return () => {
      this.listeners.delete(listener);
      this.refCount--;
      if (this.refCount <= 0) this.dispose();
    };
  };

  getVersion = (): number => this.version;

  /** Live records in creation order. */
  getAll(): WidgetRecord[] {
    return this.order
      .map((id) => this.records.get(id))
      .filter((r): r is WidgetRecord => r !== undefined);
  }

  /** Voice-widget recording flag (the runner's forced REC dot). */
  voiceRecording(): boolean {
    return this.getAll().some(
      (r) => r.type === "voice" && r.state.recording === true,
    );
  }

  // ── Internals ──────────────────────────────────────────────────────────

  private wire(): void {
    if (this.unlisteners.length > 0 || this.wired) return;
    this.wired = true;
    void (async () => {
      this.unlisteners.push(
        await listen<WidgetOpEvent>("tm-widget-op", (e) => {
          if (e.payload.run_id !== this.runId) return;
          this.apply(e.payload);
        }),
        await listen<WidgetRequestEvent>("tm-widget-request", (e) => {
          if (e.payload.run_id !== this.runId) return;
          void this.handleWidgetRequest(e.payload);
        }),
      );
      // Late attach, TWO-PHASE: an op that raced the first snapshot is
      // applied by the live listener, then WIPED when the snapshot (whose
      // records were captured before the op) lands and re-seeds. The
      // worker answers snapshots FIFO with the body's own emits and each
      // snapshot's seq is taken after the previous reply, so anything
      // that raced the first snapshot is guaranteed to be IN the second.
      await this.attach();
      await this.attach();
    })();
  }

  /** Fetch and apply one attach snapshot. */
  private async attach(): Promise<void> {
    try {
      const snap = await invoke<{
        seq: number;
        records: { id: string; type: string; props: Record<string, unknown>; state: Record<string, unknown> }[];
      }>("tm_attach_run", { runId: this.runId });
      this.seq = snap.seq;
      this.records.clear();
      this.order = [];
      for (const r of snap.records) {
        this.records.set(r.id, { id: r.id, type: r.type, props: r.props, state: r.state });
        this.order.push(r.id);
      }
      this.bump();
    } catch {
      // The run may have settled between mount and attach; the
      // settle event handles the transition.
    }
  }

  private wired = false;

  private apply(op: WidgetOpEvent): void {
    if (op.seq <= this.seq) return;
    this.seq = op.seq;
    switch (op.op) {
      case "add":
      case "patch": {
        if (!op.record) return;
        if (!this.records.has(op.record.id)) this.order.push(op.record.id);
        this.records.set(op.record.id, {
          id: op.record.id,
          type: op.record.type,
          props: op.record.props,
          state: op.record.state,
        });
        break;
      }
      case "remove": {
        this.records.delete(op.id);
        this.order = this.order.filter((x) => x !== op.id);
        break;
      }
    }
    this.bump();
  }

  /** `w.save(name)` round-trip: hand it to the mounted voice widget's
   * saver (registered under its id) and answer Rust either way. */
  private async handleWidgetRequest(req: WidgetRequestEvent): Promise<void> {
    try {
      const { saveVoiceRecording } = await import("@/widgets/voiceRecording");
      const path = await saveVoiceRecording(req.widget_id, req.name);
      await invoke("tm_widget_result", {
        runId: this.runId,
        reqId: req.req_id,
        ok: true,
        path,
        error: null,
      });
    } catch (e) {
      await invoke("tm_widget_result", {
        runId: this.runId,
        reqId: req.req_id,
        ok: false,
        path: null,
        error: e instanceof Error ? e.message : String(e),
      }).catch(() => undefined);
    }
  }

  private bump(): void {
    this.version++;
    for (const l of this.listeners) l();
  }

  private dispose(): void {
    for (const un of this.unlisteners) un();
    this.unlisteners = [];
    this.wired = false;
    // A run renderer is reused across Stage re-mounts; keep records so a
    // quick navigation back doesn't flash empty — the next subscribe
    // re-attaches and re-syncs from the snapshot anyway.
  }
}

// ── Registry ────────────────────────────────────────────────────────────────

const renderers = new Map<string, RunRenderer>();

/** The renderer for a run (created on first use). Screens and sessions
 * can be mounted at once — one renderer each. */
export function getRunRenderer(runId: string): RunRenderer {
  let r = renderers.get(runId);
  if (!r) {
    r = new RunRenderer(runId);
    renderers.set(runId, r);
  }
  return r;
}

/** Drop a settled run's renderer (tm-run-settled cleanup). */
export function releaseRunRenderer(runId: string): void {
  renderers.delete(runId);
}

/** Subscribe to one run's settle event; returns the unlisten. */
export function onRunSettled(
  runId: string,
  cb: (e: RunSettledEvent) => void,
): Promise<UnlistenFn> {
  return listen<RunSettledEvent>("tm-run-settled", (e) => {
    if (e.payload.run_id === runId) cb(e.payload);
  });
}
