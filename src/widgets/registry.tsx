/**
 * Widget registry: type id -> component.
 *
 * Props validation is the Rust runtime's job (`js/widgets.rs` —
 * `show`/`w.set` validate before a record ever crosses); the records the
 * Stage renders already carry validated, normalized per-type props. The
 * registry keeps the component map and the `WidgetControl` contract the
 * components consume.
 */

import type { ComponentType } from "react";
import { BeatmeterWidget } from "@/widgets/beatmeter";
import { BoolGridWidget } from "@/widgets/boolgrid";
import { ButtonsWidget } from "@/widgets/buttons";
import { ChartWidget } from "@/widgets/chart";
import { ChecklistWidget } from "@/widgets/checklist";
import { InputWidget } from "@/widgets/input";
import { ItemsWidget } from "@/widgets/items";
import { LockWidget } from "@/widgets/lock";
import { MediaWidget } from "@/widgets/media";
import { MultiselectWidget } from "@/widgets/multiselect";
import { RankingWidget } from "@/widgets/ranking";
import { RatingWidget } from "@/widgets/rating";
import { ProgressWidget } from "@/widgets/progress";
import { SliderWidget } from "@/widgets/slider";
import { StackWidget } from "@/widgets/stack";
import { StatWidget } from "@/widgets/stat";
import { TextWidget } from "@/widgets/text";
import { TierlistWidget } from "@/widgets/tierlist";
import { TierGridWidget } from "@/widgets/tiergrid";
import { TimerWidget } from "@/widgets/timer";
import { VoiceWidget } from "@/widgets/voice";

// ── Widget type shape ───────────────────────────────────────────────────────

/** Live snapshot of one run-audio handle (the beatmeter's `sync` source).
 * Structurally the audio manager's `AudioHandleState` — positions are
 * nominal. */
export interface AudioPositionState {
  position: number;
  duration: number;
  playing: boolean;
}

/** What the Stage injects into every widget component — thin invokes of
 * the `tm_widget_*` commands (plus the run's audio manager for
 * `observeAudio`). */
export interface WidgetControl {
  /** The widget's script-facing id (`w.id`). */
  id: string;
  /** Merge into the script-visible state snapshot (pushes as `w.state`). */
  setState(patch: Record<string, unknown>): void;
  /** Complete the widget — resolves `await w.done` with value (first wins). */
  complete(value: unknown): void;
  /** Emit a widget event (change / pick / custom) to the script. */
  emit(name: string, payload?: unknown): void;
  /**
   * Subscribe to a run-audio handle's live position — the beatmeter's
   * `sync` clock. Unthrottled (every player tick). Throws an author-facing
   * error when `id` is not a live audio handle of this run.
   */
  observeAudio(
    id: string,
    cb: (state: AudioPositionState) => void,
  ): () => void;
}

export interface WidgetComponentProps<P> {
  props: P;
  control: WidgetControl;
}

export interface WidgetType<P> {
  component: ComponentType<WidgetComponentProps<P>>;
}

/** Heterogeneous storage type — the map holds widgets of many `P`s. */
type AnyWidgetType = WidgetType<any>;

const REGISTRY = new Map<string, AnyWidgetType>();

export function defineWidget<P>(id: string, type: WidgetType<P>): void {
  REGISTRY.set(id, type as AnyWidgetType);
}

export function getWidgetType(id: string): AnyWidgetType | undefined {
  return REGISTRY.get(id);
}

export function registeredWidgetTypes(): string[] {
  return [...REGISTRY.keys()];
}

// ── Registered widget types ─────────────────────────────────────────────────

defineWidget("text", { component: TextWidget });
defineWidget("checklist", { component: ChecklistWidget });
defineWidget("buttons", { component: ButtonsWidget });
defineWidget("slider", { component: SliderWidget });
defineWidget("input", { component: InputWidget });
defineWidget("tierlist", { component: TierlistWidget });
defineWidget("timer", { component: TimerWidget });
defineWidget("media", { component: MediaWidget });
defineWidget("beatmeter", { component: BeatmeterWidget });
defineWidget("voice", { component: VoiceWidget });
defineWidget("lock", { component: LockWidget });
defineWidget("stack", { component: StackWidget });
defineWidget("progress", { component: ProgressWidget });
defineWidget("stat", { component: StatWidget });
defineWidget("chart", { component: ChartWidget });
// The question widgets beyond buttons/input/tierlist, and the inventory editor.
defineWidget("multiselect", { component: MultiselectWidget });
defineWidget("rating", { component: RatingWidget });
defineWidget("ranking", { component: RankingWidget });
defineWidget("tiergrid", { component: TierGridWidget });
defineWidget("boolgrid", { component: BoolGridWidget });
defineWidget("items", { component: ItemsWidget });
