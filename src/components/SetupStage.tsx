/**
 * Hosts the framework's onboarding script (`onboarding.js`) on a Stage —
 * the one place the setup script runs, shared by the onboarding wizard
 * (right after the install) and Settings ("run setup").
 *
 * `start_setup_script` starts the run context Rust-side (always
 * attached — setup is a UI concept) and the Stage renders its widgets off
 * the `tm-*` event stream, exactly like a screen. The script asks
 * whatever it wants through the ordinary widgets, loads the framework
 * parts the user chose and writes the answers into prompt files; when it
 * exits the run settles and `onDone` reports how it went. Leaving the
 * view mid-run tears the context down — whatever the script already
 * wrote stays, nothing is rolled back.
 */

import { useCallback, useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import { Spinner } from "@/components/ui/spinner";
import { startSetupScript } from "@/lib/frameworks";
import {
  releaseRunRenderer,
  type RunSettledEvent,
} from "@/lib/runtime/runRenderer";
import { releaseRunAudio } from "@/lib/runtime/scriptHandle";
import { Stage } from "@/widgets/stage";
import { AudioStrip } from "@/widgets/AudioStrip";

export interface SetupOutcome {
  ok: boolean;
  reason: string | null;
}

interface Props {
  /** How the script ended (also when it failed to start). */
  onDone: (outcome: SetupOutcome) => void;
  className?: string;
}

type Phase =
  | { stage: "starting" }
  | { stage: "running"; runId: string; title: string };

export function SetupStage({ onDone, className }: Props) {
  const [phase, setPhase] = useState<Phase>({ stage: "starting" });
  /** Guards double-settles (a natural end racing the unmount teardown). */
  const settledRef = useRef<string | null>(null);
  const onDoneRef = useRef(onDone);
  onDoneRef.current = onDone;

  const finish = useCallback((runId: string, outcome: SetupOutcome) => {
    if (settledRef.current === runId) return;
    settledRef.current = runId;
    releaseRunRenderer(runId);
    releaseRunAudio(runId);
    onDoneRef.current(outcome);
  }, []);

  useEffect(() => {
    let cancelled = false;
    let unlisten: UnlistenFn | null = null;
    let runId: string | null = null;
    /** Settles that arrive before the run id is known. */
    const early: RunSettledEvent[] = [];

    (async () => {
      try {
        // Listen BEFORE starting: a script with nothing to ask can exit
        // before the start command returns, and its settle must not be
        // missed.
        const stop = await listen<RunSettledEvent>("tm-run-settled", (e) => {
          if (runId === null) {
            early.push(e.payload);
            return;
          }
          if (e.payload.run_id === runId) {
            finish(runId, { ok: e.payload.ok, reason: e.payload.reason ?? null });
          }
        });
        if (cancelled) {
          stop();
          return;
        }
        unlisten = stop;
        const run = await startSetupScript();
        runId = run.run_id;
        const hit = early.find((p) => p.run_id === runId);
        if (hit) {
          finish(runId, { ok: hit.ok, reason: hit.reason ?? null });
          return;
        }
        setPhase({ stage: "running", runId: run.run_id, title: run.title });
      } catch (e) {
        if (!cancelled) {
          unlisten?.();
          unlisten = null;
          onDoneRef.current({
            ok: false,
            reason: e instanceof Error ? e.message : String(e),
          });
        }
      }
    })();

    return () => {
      cancelled = true;
      unlisten?.();
      if (runId !== null && settledRef.current !== runId) {
        // Left mid-run: tear the context down (its settle is ignored —
        // nobody is watching).
        settledRef.current = runId;
        void invoke("tm_teardown_run", { runId }).catch(() => undefined);
        releaseRunRenderer(runId);
        releaseRunAudio(runId);
      }
    };
  }, [finish]);

  if (phase.stage !== "running") {
    return (
      <div className={`grid place-items-center${className ? ` ${className}` : ""}`}>
        <Spinner className="size-6" />
      </div>
    );
  }

  return (
    <div className="flex flex-1 flex-col overflow-hidden">
      <Stage runId={phase.runId} className={className ?? "mx-auto w-full flex-1 min-h-0"} />
      {/* The run's audio surface, same as the session runner and the
          screen host: without it a script's `play` stays on the silent
          nominal clock. Renders nothing until audio plays. */}
      <AudioStrip runId={phase.runId} />
    </div>
  );
}
