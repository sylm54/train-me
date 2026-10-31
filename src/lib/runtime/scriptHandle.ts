/**
 * The webview audio manager — the Rust runtime's audio half.
 *
 * One `RunAudio` per live run, driven by `tm-audio-op` events instead of
 * the old iframe RPCs: `prepare` rows, `play` (the payload carries the
 * resolved, import-spliced manifest tree + nominal duration — Rust runs
 * the manifest pipeline), and the handle controls (`pause`/`resume`/
 * `stop`/`setVolume`/`setSpeed`/`seek`/`loopZone`). It walks the tree
 * with `ManifestPlayer` (playback is webview-side by design — HTML media
 * through the loopback server) and reports back via `tm_audio_event`
 * (~5 Hz positions, node crossings, started/ended/error) so Rust owns
 * the timing truth: `play` resolves on `started`, `end`/`mark`/`zone`
 * settle on Rust's receipt of `ended`/`node`.
 *
 * The chrome rows (the session's mini-player strip) render here too;
 * their buttons route through `tm_audio_control` so the script's own
 * `end`/waiter promises settle exactly as they would for the script's
 * methods. Renders themselves happen Rust-side — the app-wide render
 * registry (event-fed) still covers their progress.
 */

import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import { ManifestPlayer, type Segment } from "@/lib/manifestPlayer";
import { cutFrom } from "@/lib/runtime/scriptTree";

// ── Chrome rows ─────────────────────────────────────────────────────────────

/** One row of the session's audio strip (a preparing or audible script). */
export interface AudioChromeRow {
  /** Handle id (`"3"`) or prepare-only row id (`"prepare:src"`). */
  id: string;
  /** The script path as passed to `audio.play`/`prepare`. */
  src: string;
  phase: "preparing" | "playing" | "paused";
  /** Nominal seconds; 0 while preparing. */
  position: number;
  /** Nominal seconds; `Infinity` for unbounded scripts. 0 while preparing. */
  duration: number;
}

/** Live handle state (the beatmeter's `sync` clock source). */
export interface AudioHandleState {
  position: number;
  duration: number;
  playing: boolean;
}

// ── Entries ────────────────────────────────────────────────────────────────

interface AudioEntry {
  id: string;
  src: string;
  root: Segment | null;
  player: ManifestPlayer | null;
  phase: "preparing" | "playing" | "paused" | "ended";
  /** Live nominal position (media seconds — rate-independent). */
  position: number;
  /** Nominal total (may be `Infinity`). */
  duration: number;
  /** The spine static currently driving `position`, if any. */
  spine: { id: number; nominalStart: number } | null;
  lastPush: number;
  lastPushedPosition: number;
  lastPushedPlaying: boolean | null;
  /** Live (unthrottled) position subscribers — the beatmeter's clock. */
  positionListeners: Set<(state: AudioHandleState) => void>;
}

interface AudioOpEvent {
  run_id: string;
  seq: number;
  op: string;
  handle?: string | null;
  src?: string;
  args?: { tree?: Segment; duration?: number | null; name?: string; value?: number; n?: number };
}

const STATE_PUSH_MIN_MS = 200;

// ── RunAudio ────────────────────────────────────────────────────────────────

export class RunAudio {
  private entries = new Map<string, AudioEntry>();
  private rows: AudioChromeRow[] = [];
  private readonly listeners = new Set<() => void>();
  private unlisteners: UnlistenFn[] = [];
  private refCount = 0;
  private attached = false;

  constructor(readonly runId: string) {}

  // ── Store plumbing (useSyncExternalStore-compatible) ──────────────────

  subscribe = (listener: () => void): (() => void) => {
    this.refCount++;
    void this.wire();
    this.listeners.add(listener);
    return () => {
      this.listeners.delete(listener);
      this.refCount--;
      if (this.refCount <= 0) this.dispose();
    };
  };

  getRows = (): readonly AudioChromeRow[] => this.rows;

  /** Subscribe to a handle's live nominal position — unthrottled (fires
   * on every player tick); the immediate first call hands back the
   * current snapshot. Throws an author-facing error for an unknown id
   * (stale/never-played handles are the usual cause). Handles that
   * already ended stay observable (frozen position, `playing: false`). */
  observe(id: string, cb: (state: AudioHandleState) => void): () => void {
    const entry = this.entries.get(id);
    if (!entry) {
      throw new Error(
        `sync handle "${id}": no such audio handle — pass the handle audio.play returned`,
      );
    }
    entry.positionListeners.add(cb);
    cb({
      position: entry.position,
      duration: entry.duration,
      playing: entry.phase === "playing",
    });
    return () => {
      entry.positionListeners.delete(cb);
    };
  }

  /** Chrome controls route through Rust (`tm_audio_control`) so `end`
   * and the script's waiters settle exactly like the script's own ops. */
  control(id: string, op: "pause" | "resume" | "stop"): void {
    void invoke("tm_audio_control", { runId: this.runId, handle: id, op }).catch(
      () => undefined,
    );
  }

  /** Stop every player + drop listeners (unmount cleanup). The Rust side
   * tears the run's audio down with the run itself. */
  private dispose(): void {
    for (const entry of this.entries.values()) this.finishEntry(entry);
    for (const un of this.unlisteners) un();
    this.unlisteners = [];
    if (this.attached) {
      this.attached = false;
      void invoke("tm_audio_detach", { runId: this.runId }).catch(() => undefined);
    }
  }

  // ── Event handling ──────────────────────────────────────────────────────

  private async wire(): Promise<void> {
    if (this.unlisteners.length > 0) return;
    this.unlisteners.push(
      await listen<AudioOpEvent>("tm-audio-op", (e) => {
        if (e.payload.run_id !== this.runId) return;
        this.apply(e.payload);
      }),
    );
    // Register as the run's audio surface AFTER the listener is live, so
    // a play op can never race the registration: Rust routes plays to
    // the webview only when a surface is registered — otherwise the
    // nominal clock, and no op is ever lost to a missing listener.
    this.attached = true;
    void invoke("tm_audio_attach", { runId: this.runId }).catch(() => undefined);
  }

  private apply(op: AudioOpEvent): void {
    switch (op.op) {
      case "prepare": {
        if (!op.src) return;
        this.upsertRow({ id: `prepare:${op.src}`, src: op.src, phase: "preparing", position: 0, duration: 0 });
        break;
      }
      case "prepareDone": {
        if (op.src) this.removeRow(`prepare:${op.src}`);
        break;
      }
      case "play": {
        if (!op.src || !op.handle) return;
        this.removeRow(`prepare:${op.src}`);
        const entry: AudioEntry = {
          id: op.handle,
          src: op.src,
          root: op.args?.tree ?? null,
          player: null,
          phase: "playing",
          position: 0,
          duration: op.args?.duration ?? (op.args?.tree ? nominalOf(op.args.tree) : 0),
          spine: null,
          lastPush: 0,
          lastPushedPosition: -1,
          lastPushedPlaying: null,
          positionListeners: new Set(),
        };
        this.entries.set(entry.id, entry);
        this.updateRow(entry);
        this.startWalk(entry);
        break;
      }
      case "pause": {
        const entry = op.handle ? this.entries.get(op.handle) : undefined;
        if (entry && entry.phase === "playing" && entry.player) {
          entry.player.pause();
          entry.phase = "paused";
          this.updateRow(entry);
          this.emitPosition(entry);
        }
        break;
      }
      case "resume": {
        const entry = op.handle ? this.entries.get(op.handle) : undefined;
        if (entry && entry.phase === "paused" && entry.player) {
          entry.player.resume();
          entry.phase = "playing";
          this.updateRow(entry);
          this.emitPosition(entry);
        }
        break;
      }
      case "stop": {
        const entry = op.handle ? this.entries.get(op.handle) : undefined;
        if (entry) this.finishEntry(entry);
        break;
      }
      case "setVolume": {
        const entry = op.handle ? this.entries.get(op.handle) : undefined;
        if (entry?.player && typeof op.args?.value === "number") {
          entry.player.setVolume(op.args.value);
        }
        break;
      }
      case "setSpeed": {
        const entry = op.handle ? this.entries.get(op.handle) : undefined;
        if (entry?.player && typeof op.args?.value === "number") {
          entry.player.setSpeed(op.args.value);
        }
        break;
      }
      case "seek":
      case "loopZone": {
        const entry = op.handle ? this.entries.get(op.handle) : undefined;
        const name = op.args?.name;
        if (!entry || !entry.root || !name || entry.phase === "ended") return;
        const path = findPath(entry.root, name);
        if (!path) return;
        entry.player?.stop();
        entry.spine = null;
        entry.phase = "playing";
        this.updateRow(entry);
        const wrap =
          op.op === "loopZone"
            ? (zone: Segment) =>
                wrapZone(
                  zone,
                  typeof op.args?.n === "number"
                    ? Math.max(1, Math.trunc(op.args.n))
                    : Number.MAX_SAFE_INTEGER,
                )
            : undefined;
        this.startWalk(entry, cutFrom(path, wrap));
        break;
      }
    }
  }

  /** Begin (or restart, after seek/loopZone) a walk from `root`. */
  private startWalk(entry: AudioEntry, root?: Segment): void {
    const tree = root ?? entry.root;
    if (!tree) return;
    if (!entry.player) {
      entry.player = this.createPlayer(entry);
    }
    // `started` resolves Rust's `play` promise; the walk's audio follows.
    void invoke("tm_audio_event", {
      runId: this.runId,
      handle: entry.id,
      event: "started",
    }).catch(() => undefined);
    entry.phase = "playing";
    this.updateRow(entry);
    this.emitPosition(entry);
    entry.player.start(tree).catch(() => undefined);
  }

  private createPlayer(entry: AudioEntry): ManifestPlayer {
    let player: ManifestPlayer;
    // eslint-disable-next-line @typescript-eslint/no-this-alias
    const self = this;
    player = new ManifestPlayer({
      onPlayingChange: () => {
        /* phase is driven by the handle ops, not per-segment blips */
      },
      onEnded: () => self.finishEntry(entry),
      onError: (e) => {
        void invoke("tm_audio_event", {
          runId: self.runId,
          handle: entry.id,
          event: "error",
          name: String(e),
        }).catch(() => undefined);
        self.finishEntry(entry);
      },
      readImport: async (manifestPath) => {
        const read = await invoke<{ root: Segment }>("read_manifest", { manifestPath });
        return read.root;
      },
      onNode: (node) => {
        void invoke("tm_audio_event", {
          runId: self.runId,
          handle: entry.id,
          event: "node",
          name: node.name,
          position: entry.position,
        }).catch(() => undefined);
      },
      onStaticStart: (info) => {
        if (!info.spine) return;
        entry.spine = { id: info.segmentId, nominalStart: info.nominalStart };
        entry.position = info.nominalStart;
        self.pushState(entry, true);
        self.emitPosition(entry);
      },
      onProgress: (state) => {
        if (!entry.spine || state.segmentId !== entry.spine.id) return;
        entry.position = entry.spine.nominalStart + state.currentTime;
        self.pushState(entry);
        self.emitPosition(entry);
      },
    });
    return player;
  }

  /** Terminal for a handle: destroy the player, drop the chrome row. */
  private finishEntry(entry: AudioEntry): void {
    if (entry.phase === "ended") return;
    entry.phase = "ended";
    // Report the terminal state so Rust settles `end` and refreshes the
    // handle cache — natural end has no other reporter. The error path
    // reports "error" first and falls through to here; the worker's
    // `end_settled` guard makes the follow-up "ended" a no-op there.
    void invoke("tm_audio_event", {
      runId: this.runId,
      handle: entry.id,
      event: "ended",
      position: entry.position,
    }).catch(() => undefined);
    entry.player?.destroy();
    entry.player = null;
    this.emitPosition(entry);
    this.removeRow(entry.id);
  }

  /** Fan a position/phase snapshot out to the unthrottled observers. */
  private emitPosition(entry: AudioEntry): void {
    if (entry.positionListeners.size === 0) return;
    const state: AudioHandleState = {
      position: entry.position,
      duration: entry.duration,
      playing: entry.phase === "playing",
    };
    for (const cb of entry.positionListeners) cb(state);
  }

  /** Push handle state to Rust (~5 Hz, forced on phase/start changes) —
   * the feed behind the script's position getters and timeUntil math. */
  private pushState(entry: AudioEntry, force = false): void {
    const now = Date.now();
    const playing = entry.phase === "playing";
    if (!force) {
      if (now - entry.lastPush < STATE_PUSH_MIN_MS) return;
      if (
        playing === entry.lastPushedPlaying &&
        Math.abs(entry.position - entry.lastPushedPosition) < 0.05
      ) {
        return;
      }
    }
    entry.lastPush = now;
    entry.lastPushedPosition = entry.position;
    entry.lastPushedPlaying = playing;
    void invoke("tm_audio_event", {
      runId: this.runId,
      handle: entry.id,
      event: "position",
      position: entry.position,
    }).catch(() => undefined);
    this.updateRow(entry);
  }

  // ── Chrome row plumbing ──────────────────────────────────────────────────

  private updateRow(entry: AudioEntry): void {
    if (entry.phase === "ended") {
      this.removeRow(entry.id);
      return;
    }
    this.upsertRow({
      id: entry.id,
      src: entry.src,
      phase: entry.phase,
      position: entry.position,
      duration: entry.duration,
    });
  }

  private upsertRow(row: AudioChromeRow): void {
    const idx = this.rows.findIndex((r) => r.id === row.id);
    this.rows =
      idx >= 0
        ? this.rows.map((r, i) => (i === idx ? row : r))
        : [...this.rows, row];
    this.notify();
  }

  private removeRow(id: string): void {
    if (!this.rows.some((r) => r.id === id)) return;
    this.rows = this.rows.filter((r) => r.id !== id);
    this.notify();
  }

  private notify(): void {
    for (const l of this.listeners) l();
  }
}

/** Nominal duration of a resolved tree (import splicing happened
 * Rust-side; imports left are defensively costless). */
function nominalOf(root: Segment): number {
  // Local port of scriptTree.segmentDuration's totals — the Rust payload
  // normally carries the number; this is the fallback.
  const walk = (seg: Segment): number => {
    switch (seg.type) {
      case "sequence":
        return seg.children.reduce((s, c) => s + walk(c), 0);
      case "static":
        return seg.duration;
      case "random":
        return seg.options.length > 0 ? walk(seg.options[0]) : 0;
      case "scramble":
        return seg.options.reduce((s, c) => s + walk(c), 0);
      case "loop":
        return seg.loops * walk(seg.child);
      case "background":
        return 0;
      case "overlay":
        if (typeof seg.duration === "number") return seg.duration;
        return seg.parts.reduce(
          (m, p) => Math.max(m, p.looped ? Infinity : walk(p.segment)),
          0,
        );
      case "zone":
        return walk(seg.child);
      case "mark":
      case "import":
        return 0;
      default:
        return 0;
    }
  };
  return walk(root);
}

/** Root-first path to a named zone/mark (local port of findNodePath —
 * the Rust side validated the name already; a miss is defensive). */
function findPath(root: Segment, name: string): Segment[] | null {
  if ((root.type === "zone" || root.type === "mark") && root.name === name) {
    return [root];
  }
  const children: Segment[] =
    root.type === "sequence"
      ? root.children
      : root.type === "random" || root.type === "scramble"
        ? root.options
        : root.type === "loop"
          ? [root.child]
          : root.type === "background"
            ? [root.layer]
            : root.type === "overlay"
              ? root.parts.map((p) => p.segment)
              : root.type === "zone"
                ? [root.child]
                : [];
  for (const child of children) {
    const path = findPath(child, name);
    if (path) return [root, ...path];
  }
  return null;
}

/** loopZone's wrap: the target zone looped `loops` times in total — the
 * loop node ends the walk after the final pass and playback continues
 * with what follows the cut. An absent `n` loops until stop/seek. */
function wrapZone(zone: Segment, loops: number): Segment {
  return { type: "loop", loops, child: zone };
}

// ── Registry ────────────────────────────────────────────────────────────────

const audios = new Map<string, RunAudio>();

/** The audio manager for a run (created on first use). */
export function getRunAudio(runId: string): RunAudio {
  let a = audios.get(runId);
  if (!a) {
    a = new RunAudio(runId);
    audios.set(runId, a);
  }
  return a;
}

/** Drop a settled run's audio manager. */
export function releaseRunAudio(runId: string): void {
  audios.delete(runId);
}
