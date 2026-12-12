/**
 * The webview's per-run renderer store — the Rust runtime's widget half.
 *
 * One `RunRenderer` per live `run_id`, fed by `tm-widget-op` events
 * (add/patch/remove in per-run seq order) and seeded by the
 * `tm_attach_run` snapshot on first subscribe (late attach: session
 * open, screen navigation, program overlay). The Stage renders whatever
 * the store holds; nothing here validates — Rust validated every record
 * before it crossed. A refused attach is retried with backoff, and while
 * it keeps failing its reason is readable (`getAttachError`) — an empty
 * Stage is never left without a say.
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

/** Backoff before each extra attach attempt once both snapshots of a
 * pass were refused (see `RunRenderer.wire`). */
const ATTACH_RETRY_DELAYS = [500, 1000, 2000];

export class RunRenderer {
  private records = new Map<string, WidgetRecord>();
  private order: string[] = [];
  private listeners = new Set<() => void>();
  private version = 0;
  /** Highest applied seq — stale events (post-attach replays) drop. */
  private seq = 0;
  private unlisteners: UnlistenFn[] = [];
  private refCount = 0;
  /** Live ops applied while a snapshot is in flight — they postdate it. */
  private racing: WidgetOpEvent[] = [];
  private attaching = false;
  /** The last refused attach and how many refused in a row — readable
   * through `getAttachError` once both snapshots of a pass refused. */
  private attachError: string | null = null;
  private attachFailures = 0;
  /** The current `wire` pass — a disposed one stops retrying. */
  private wirePass = 0;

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

  /** Why the run could not be attached — null until both snapshots of a
   * pass refused, and again once one lands. */
  getAttachError = (): string | null =>
    this.attachFailures >= 2 ? this.attachError : null;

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
    const pass = ++this.wirePass;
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
      // Both snapshots refused (a worker slow to reach its loop, a run
      // that already left): ask again with backoff while somebody is
      // watching. Until one lands the reason stays readable
      // (`getAttachError`) — a stage that cannot fill itself says why
      // instead of sitting on an empty placeholder.
      for (const delay of ATTACH_RETRY_DELAYS) {
        if (this.attachError === null || pass !== this.wirePass || this.refCount === 0) break;
        await new Promise((resolve) => setTimeout(resolve, delay));
        if (pass !== this.wirePass || this.refCount === 0) break;
        await this.attach();
      }
    })();
  }

  /** Fetch and apply one attach snapshot. */
  private async attach(): Promise<void> {
    // A dispose mid-flight (quick unmount) retires the pass: a snapshot
    // that outlived it lands on nobody's state.
    const pass = this.wirePass;
    this.attaching = true;
    try {
      const snap = await invoke<{
        seq: number;
        records: { id: string; type: string; props: Record<string, unknown>; state: Record<string, unknown> }[];
      }>("tm_attach_run", { runId: this.runId });
      if (pass !== this.wirePass) return;
      this.attaching = false;
      const racing = this.racing;
      this.racing = [];
      this.seq = snap.seq;
      this.records.clear();
      this.order = [];
      for (const r of snap.records) {
        this.records.set(r.id, { id: r.id, type: r.type, props: r.props, state: r.state });
        this.order.push(r.id);
      }
      // Ops the live listener applied meanwhile were emitted AFTER this
      // snapshot was taken (seq order is the worker's): the re-seed above
      // dropped them, so they are replayed. Older ones the snapshot
      // already reflects fail `apply`'s seq check on their own.
      for (const op of racing) this.apply(op);
      this.attachError = null;
      this.attachFailures = 0;
      this.bump();
    } catch (e) {
      if (pass !== this.wirePass) return;
      this.attaching = false;
      this.racing = [];
      // The run may have settled between mount and attach; the settle
      // event handles the transition. If none does, `wire` asks again.
      this.attachError = e instanceof Error ? e.message : String(e);
      this.attachFailures++;
      this.bump();
    }
  }

  private wired = false;

  private apply(op: WidgetOpEvent): void {
    if (op.seq <= this.seq) return;
    this.seq = op.seq;
    if (this.attaching) this.racing.push(op);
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
    this.wirePass++;
    this.attaching = false;
    this.racing = [];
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
