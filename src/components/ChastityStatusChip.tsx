/**
 * The app-level chastity status chip (Today's header row).
 *
 * Reads `get_chastity_state` and renders a chip: a lock icon plus
 * "Locked · 3d 4h" (from `locked_at`) or "Unlocked". Clicking opens a
 * small popover with the state and the existing unlock path
 * (`chastity_unlock` — the same command the lock widget and unlock gates
 * use; the revealed code is shown here too). Locking stays user-only via
 * the lock widget/settings — the chip never locks.
 *
 * Refreshes on `chastity-changed` (emitted by every lock/unlock command,
 * so widget- and setup-script-driven transitions land here too) and on
 * `v2-reconciled`.
 */

import { useCallback, useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { Lock, LockOpen } from "lucide-react";
import { Button } from "@/components/ui/button";
import { logActivity } from "@/lib/activity";

/** Mirrors src-tauri/src/chastity.rs `ChastityState`. */
interface ChastityState {
  locked: boolean;
  hidden_string: string | null;
  revealed: boolean;
  locked_at: string | null;
}

/** `chastity-changed` payload — status only, never the hidden code. */
interface ChastityStatus {
  locked: boolean;
  locked_at: string | null;
}

/** `3d 4h` / `2h 5m` / `5m` — elapsed since `locked_at`, coarse first. */
function lockedFor(lockedAt: string | null): string | null {
  if (!lockedAt) return null;
  const start = Date.parse(lockedAt);
  if (!Number.isFinite(start)) return null;
  let s = Math.max(0, Math.floor((Date.now() - start) / 1000));
  const d = Math.floor(s / 86400);
  s %= 86400;
  const h = Math.floor(s / 3600);
  s %= 3600;
  const m = Math.floor(s / 60);
  if (d > 0) return `${d}d ${h}h`;
  if (h > 0) return `${h}h ${m}m`;
  return `${m}m`;
}

export function ChastityStatusChip() {
  const [state, setState] = useState<ChastityState | null>(null);
  const [open, setOpen] = useState(false);
  const [busy, setBusy] = useState(false);
  const [revealed, setRevealed] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const chipRef = useRef<HTMLButtonElement | null>(null);
  const [panelStyle, setPanelStyle] = useState<React.CSSProperties>({});

  const load = useCallback(() => {
    invoke<ChastityState>("get_chastity_state")
      .then(setState)
      .catch(() => setState(null));
  }, []);
  useEffect(load, [load]);

  useEffect(() => {
    const unlisten = listen<ChastityStatus>("chastity-changed", load);
    const reconciled = listen("v2-reconciled", load);
    return () => {
      void unlisten.then((f) => f());
      void reconciled.then((f) => f());
    };
  }, [load]);

  const toggle = () => {
    if (open) {
      setOpen(false);
      return;
    }
    const rect = chipRef.current?.getBoundingClientRect();
    if (rect) {
      setPanelStyle({
        top: rect.bottom + 8,
        right: Math.max(8, window.innerWidth - rect.right),
      });
    }
    setOpen(true);
  };

  const unlock = async () => {
    setBusy(true);
    setError(null);
    try {
      const next = await invoke<ChastityState>("chastity_unlock");
      setState(next);
      setRevealed(next.hidden_string);
      await logActivity("chastity", "unlock", "status chip");
    } catch (e) {
      setError(String(e));
    } finally {
      setBusy(false);
    }
  };

  const locked = state?.locked ?? false;
  const for_ = lockedFor(state?.locked_at ?? null);

  return (
    <>
      <button
        ref={chipRef}
        onClick={toggle}
        aria-expanded={open}
        className={`flex items-center gap-1.5 rounded-full border px-3 py-1.5 text-xs transition-colors ${
          locked
            ? "border-[var(--color-pink-400)] bg-[var(--color-pink-50)] text-[var(--color-foreground)]"
            : "border-[var(--color-border)] text-[var(--color-muted-foreground)]"
        }`}
        title={locked ? "Chastity: locked" : "Chastity: unlocked"}
      >
        {locked ? (
          <Lock className="size-3.5 text-[var(--color-pink-600)]" />
        ) : (
          <LockOpen className="size-3.5" />
        )}
        {locked ? (
          <span className="font-medium">
            Locked{for_ !== null && <> · {for_}</>}
          </span>
        ) : (
          <span>Unlocked</span>
        )}
      </button>

      {open && (
        <>
          {/* Click-away catcher (the popover itself is fixed-positioned so
              Today's scroll container can't clip it). */}
          <div className="fixed inset-0 z-40" onClick={() => setOpen(false)} />
          <div
            className="fixed z-50 w-72 rounded-xl border border-[var(--color-border)] bg-[var(--color-popover)] p-4 text-sm shadow-lg"
            style={panelStyle}
          >
            <div className="mb-2 flex items-center gap-2 font-semibold">
              {locked ? (
                <Lock className="size-4 text-[var(--color-pink-600)]" />
              ) : (
                <LockOpen className="size-4" />
              )}
              {locked ? "Device locked" : "Device unlocked"}
            </div>
            <div className="text-xs text-[var(--color-muted-foreground)]">
              {locked
                ? for_ !== null
                  ? `Locked for ${for_}.`
                  : "Locked."
                : "No lock is set. Locking happens through a lock widget or Settings — never the agent."}
            </div>

            {revealed !== null && (
              <div className="mt-3 rounded-md border border-[var(--color-pink-400)] bg-[var(--color-pink-50)] p-2 text-xs">
                Your code:{" "}
                <span className="font-mono font-semibold">{revealed}</span>
              </div>
            )}

            {locked && (
              <div className="mt-3">
                <Button size="sm" variant="outline" disabled={busy} onClick={() => void unlock()}>
                  Unlock
                </Button>
              </div>
            )}
            {error && (
              <div className="mt-2 text-xs text-[var(--color-danger)]">{error}</div>
            )}
          </div>
        </>
      )}
    </>
  );
}
