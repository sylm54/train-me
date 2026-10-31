/**
 * The screen host — where a `screens/*.js` stay-mounted run context
 * mounts (§7).
 *
 * Navigation opens this view with the screen's path; `open_screen`
 * starts the run context Rust-side (always attached — screens are a UI
 * concept) and the Stage renders it off the `tm-*` event stream, exactly
 * like a session minus the occurrence chrome. The body never resolves:
 * the context lives until navigation unmounts this view, which tears it
 * down (`tm_teardown_run`) — nothing records engine-side, so there is
 * no give-up and no outcome screen. A settle event here means the body
 * ENDED on its own (a bug for a screen): show why and hand back.
 */

import { useCallback, useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { ArrowLeft } from "lucide-react";
import { Button } from "@/components/ui/button";
import { Spinner } from "@/components/ui/spinner";
import {
  onRunSettled,
  releaseRunRenderer,
  type RunSettledEvent,
} from "@/lib/runtime/runRenderer";
import { releaseRunAudio } from "@/lib/runtime/scriptHandle";
import { openScreen } from "@/lib/v2";
import type { View } from "@/lib/views";
import { AudioStrip } from "@/widgets/AudioStrip";
import { Stage } from "@/widgets/stage";

interface Props {
  /** Sandbox-relative screen path (`screens/dashboard.js`). */
  path: string;
  navigate: (v: View) => void;
}

type Phase =
  | { stage: "loading" }
  | { stage: "error"; message: string }
  | { stage: "running"; runId: string; title: string }
  | { stage: "ended"; failed: boolean; reason: string | null };

export function ScreenView({ path, navigate }: Props) {
  const [phase, setPhase] = useState<Phase>({ stage: "loading" });
  /** Guards double-settles (a natural end racing the unmount teardown). */
  const settledRef = useRef<string | null>(null);

  // A screen settling means its body ENDED (screens never resolve by
  // design) — dead context, show why and hand back.
  const showEnded = useCallback((e: RunSettledEvent) => {
    if (settledRef.current === e.run_id) return;
    settledRef.current = e.run_id;
    releaseRunRenderer(e.run_id);
    releaseRunAudio(e.run_id);
    setPhase({
      stage: "ended",
      failed: !e.ok,
      reason: e.ok ? null : e.reason ?? "screen failed",
    });
  }, []);

  useEffect(() => {
    let cancelled = false;
    let unlisten: (() => void) | null = null;
    setPhase({ stage: "loading" });

    openScreen(path)
      .then(async (run) => {
        if (cancelled) {
          // Nobody is watching anymore — tear the context down (nothing
          // was recorded; a screen can simply be re-opened).
          void invoke("tm_teardown_run", { runId: run.run_id }).catch(() => undefined);
          return;
        }
        setPhase({ stage: "running", runId: run.run_id, title: run.title });
        unlisten = await onRunSettled(run.run_id, showEnded);
      })
      .catch((e) => {
        if (!cancelled) setPhase({ stage: "error", message: String(e) });
      });

    return () => {
      cancelled = true;
      unlisten?.();
    };
  }, [path, showEnded]);

  // Teardown on navigation — the stay-mounted context dies with the view
  // that hosts it (unless the body already ended on its own).
  const running = phase.stage === "running" ? phase.runId : null;
  useEffect(() => {
    if (!running) return;
    return () => {
      if (settledRef.current === null) {
        void invoke("tm_teardown_run", { runId: running }).catch(() => undefined);
      }
      releaseRunRenderer(running);
      releaseRunAudio(running);
    };
  }, [running]);

  if (phase.stage === "loading") {
    return (
      <div className="flex-1 grid place-items-center">
        <Spinner className="size-6" />
      </div>
    );
  }
  if (phase.stage === "error") {
    return <Ended failed message={phase.message} onBack={() => navigate("today")} />;
  }
  if (phase.stage === "ended") {
    return (
      <Ended
        failed={phase.failed}
        message={phase.reason ?? "The screen ended on its own — screens stay mounted until you navigate away."}
        onBack={() => navigate("today")}
      />
    );
  }

  return (
    <div className="flex-1 flex flex-col overflow-hidden">
      <div className="max-w-2xl w-full mx-auto px-4 pt-6 pb-2 flex items-center justify-between gap-4">
        <h1 className="truncate text-lg font-bold">{phase.title}</h1>
        <Button
          variant="ghost"
          className="shrink-0"
          onClick={() => navigate("today")}
        >
          <ArrowLeft className="size-4" /> Close
        </Button>
      </div>

      {/* The stage: this screen's blocks, live. */}
      <Stage runId={phase.runId} className="mx-auto w-full flex-1 min-h-0 px-4 pb-6" />

      {/* Screen audio chrome: same strip the session runner mounts. */}
      <AudioStrip runId={phase.runId} />
    </div>
  );
}

function Ended({
  failed,
  message,
  onBack,
}: {
  failed: boolean;
  message: string;
  onBack: () => void;
}) {
  return (
    <div className="flex-1 grid place-items-center p-6">
      <div className="text-center space-y-3 max-w-sm">
        <div className={`text-sm ${failed ? "text-[var(--color-danger)]" : "text-muted-foreground"}`}>
          {message}
        </div>
        <Button variant="outline" onClick={onBack}>
          <ArrowLeft className="size-4" /> Back to Today
        </Button>
      </div>
    </div>
  );
}
