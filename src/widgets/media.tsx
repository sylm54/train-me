/**
 * `media` — a slideshow block for the flow Stage (the old `<visual>` tag,
 * now a widget). A normal block: give it `h` (px) or let it fill its
 * frame; full-bleed behind other content is a `stack` with a `fill` child.
 *
 * Two ways to source slides:
 *
 *  - **Source** (default): props mirror the old visual tag config —
 *    `source`/`niche`/`tags`/`block`/`query`/`order`/`every`/`bpm`/`count`/
 *    `captions`/`effect`/`lines`. The playlist resolves through the
 *    `visual_fetch` command exactly as the player overlay used to: the
 *    backend serves it from its on-disk playlist cache (keyed by a hash of
 *    the config) and downloads what is missing. Identical consecutive
 *    configs reuse the running stage — the JSON-key dedupe below is the
 *    frontend half of that cache (the overlay's `visualKeyRef`).
 *  - **file / url**: local or remote slides with no source machinery.
 *    `file` is a sandbox-relative path (or array) served through the
 *    audio server's `/files` route; `url` is a raw http(s) URL (or array).
 *    Tempo, effects, and captions still apply — only the playlist source
 *    changes.
 *
 * The slideshow itself is `VisualStage` unchanged (crossfade, CSS effects,
 * captions). Media has no `done` — it runs until the script removes it.
 * Each advance emits `tick` with the new slide index.
 */

import { useEffect, useMemo, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import {
  VisualStage,
  type VisualConfig,
  type VisualSlide,
} from "@/components/VisualStage";
import { fileUrlForPath } from "@/lib/audioUrl";
import type { WidgetComponentProps } from "@/widgets/registry";

// ── Source vocabulary (mirrors src-tauri/src/visual.rs consts) ──────────────




/** Default slide interval bounds (s) — `visual::DEFAULT_EVERY_MIN/MAX`. */
/** Default playlist size — `visual::DEFAULT_COUNT`. */

// ── Props (author-facing) ───────────────────────────────────────────────────

/** Validated `media` props, normalized from the author's shorthand. */
export interface MediaWidgetProps {
  source: string;
  /** The `niche` prop: comma string or array, lowercased + deduped. */
  niches: string[];
  tags: string[];
  block: string[];
  query?: string;
  order?: string;
  everyMin: number;
  everyMax: number;
  count: number;
  captions: "off" | "meta";
  effects: string[];
  /** Authored caption lines, shuffled per playback. */
  lines: string[];
  /** `file` prop: sandbox-relative slide paths (`/files` route). */
  files?: string[];
  /** `url` prop: raw http(s) slide URLs. */
  urls?: string[];
  /** Block height (px) for direct flow use; absent = fill the frame
   * (floored at `min-h-60` as a flow block, the whole slot in a stack
   * `fill`). */
  h?: number;
}

/**
 * Validate `media` props. Throws author-facing errors (the `show`/`set`
 * rejection). Also the validator behind `media.prefetch`, which takes the
 * same object minus the stage layout.
 */
/** Build the backend's `VisualConfig` (serde field names) for `visual_fetch`. */
/** Build the backend's `VisualConfig` (serde field names) for
 * `visual_fetch` — the validated props map straight onto it (Rust
 * validated; this is pure plumbing for the playlist fetch). */
function toVisualConfig(p: MediaWidgetProps): VisualConfig {
  return {
    source: p.source,
    niches: p.niches,
    tags: p.tags,
    block: p.block,
    ...(p.query === undefined ? {} : { query: p.query }),
    ...(p.order === undefined ? {} : { order: p.order }),
    every_min: p.everyMin,
    every_max: p.everyMax,
    count: p.count,
    captions: p.captions,
    effects: p.effects,
    lines: p.lines,
  };
}

// ── Slide building for file/url modes ───────────────────────────────────────

const VIDEO_EXT = /\.(mp4|webm|mov|m4v|ogv)(\?|#|$)/i;

function kindForUrl(url: string): "video" | "image" {
  return VIDEO_EXT.test(url) ? "video" : "image";
}

// ── Widget ──────────────────────────────────────────────────────────────────

export function MediaWidget({
  props,
  control,
}: WidgetComponentProps<MediaWidgetProps>) {
  // file → url → source: at most one is in play (validated exclusive).
  const mode: "files" | "urls" | "source" = props.files
    ? "files"
    : props.urls
      ? "urls"
      : "source";

  const [slides, setSlides] = useState<VisualSlide[] | null>(null);
  const [error, setError] = useState<string | null>(null);
  /**
   * JSON of the config whose playlist is loaded — the frontend half of the
   * config-hash cache (the overlay's `visualKeyRef`): identical consecutive
   * configs (a re-render, a loop re-entry) reuse the running stage, only a
   * changed config fetches again.
   */
  const keyRef = useRef<string | null>(null);

  // The slideshow config drives tempo/effects/captions in EVERY mode; only
  // the playlist source differs. Memoized because it seeds the fetch key.
  const config = useMemo(() => toVisualConfig(props), [props]);
  const configKey = mode === "source" ? JSON.stringify(config) : null;

  // Source mode: resolve the playlist through `visual_fetch`, superseded by
  // any newer config (a `w.set` mid-fetch must not land a stale playlist).
  useEffect(() => {
    if (mode !== "source" || !config) return;
    if (keyRef.current === configKey) return;
    keyRef.current = configKey;
    setSlides(null);
    setError(null);
    let live = true;
    invoke<VisualSlide[]>("visual_fetch", { config })
      .then((s) => {
        if (live) setSlides(s);
      })
      .catch((e) => {
        if (live) {
          setSlides([]);
          setError(String(e));
        }
      });
    return () => {
      live = false;
    };
  }, [mode, config, configKey]);

  // file/url modes: build slides directly — files through the `/files`
  // route, urls verbatim. No source machinery, no playlist cache.
  useEffect(() => {
    if (mode === "source") return;
    let live = true;
    const paths = mode === "files" ? props.files! : props.urls!;
    const built = Promise.all(
      paths.map(async (p) => ({
        url: mode === "files" ? await fileUrlForPath(p) : p,
        kind: kindForUrl(p),
      })),
    );
    built
      .then((s) => {
        if (live) setSlides(s);
      })
      .catch((e) => {
        if (live) {
          setSlides([]);
          setError(String(e));
        }
      });
    return () => {
      live = false;
    };
  }, [mode, props.files, props.urls]);

  // The slideshow needs a positioned, sized frame (VisualStage is
  // `absolute inset-0`): `h` fixes it; otherwise the widget fills its
  // frame — as a flow block that floors at `min-h-60`, in a stack `fill`
  // slot it stretches to the whole slot.
  return (
    <div
      className={
        props.h !== undefined
          ? "relative w-full overflow-hidden rounded-xl border border-[var(--color-border)]"
          : "relative h-full min-h-60 w-full overflow-hidden rounded-xl border border-[var(--color-border)]"
      }
      style={props.h !== undefined ? { height: props.h } : undefined}
    >
      <VisualStage
        config={config}
        slides={slides}
        error={error}
        playing
        onSlideIndex={(index) => control.emit("tick", index)}
      />
    </div>
  );
}
