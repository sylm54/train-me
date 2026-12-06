/**
 * Chastity lock setup — lock a real device with a secret code the app
 * hides. Shared by Settings (where it lives as a card); the onboarding
 * wizard leaves it to the framework's setup script.
 */

import { useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { AlertCircle, CheckCircle2, Loader2, Lock } from "lucide-react";
import { logActivity } from "@/lib/activity";

export function ChastitySetup() {
  const [secret, setSecret] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [locked, setLocked] = useState(false);

  // Locking is always available — re-locking simply sets a fresh code.
  const lock = async () => {
    const trimmed = secret.trim();
    if (!trimmed) return;
    setBusy(true);
    setError(null);
    try {
      await invoke("chastity_lock", { secret: trimmed });
      setSecret("");
      setLocked(true);
      await logActivity("chastity", "lock", "settings setup");
    } catch (e) {
      setError(String(e));
    } finally {
      setBusy(false);
    }
  };

  return (
    <section className="border border-[var(--color-border)] rounded-lg bg-[var(--color-surface)] p-4 space-y-3">
      <div className="flex items-start gap-3">
        <div className="size-8 rounded-md bg-[var(--color-pink-100)] text-[var(--color-pink-700)] grid place-items-center shrink-0">
          <Lock size={16} />
        </div>
        <div className="min-w-0">
          <h3 className="text-sm font-medium">Chastity lock</h3>
          <p className="text-xs text-[var(--color-muted-foreground)] mt-0.5">
            Lock a real device (a lockbox, a cage…) with a secret code. The app
            hides the code — once locked, only the agent can release you, and it
            decides when through your training.
          </p>
        </div>
      </div>

      <div className="flex flex-wrap items-center gap-2">
        <input
          type="password"
          value={secret}
          onChange={(e) => setSecret(e.target.value)}
          placeholder="Code the device locks with"
          autoComplete="off"
          spellCheck={false}
          disabled={busy}
          onKeyDown={(e) => {
            if (e.key === "Enter") {
              e.preventDefault();
              void lock();
            }
          }}
          className="flex-1 min-w-[200px] font-mono text-sm border border-[var(--color-border)] rounded-md px-3 py-2 bg-white focus:outline-none focus:ring-2 focus:ring-[var(--color-pink-300)]"
        />
        <button
          onClick={() => void lock()}
          disabled={busy || !secret.trim()}
          className="px-3 py-2 text-sm rounded-md bg-[var(--color-pink-400)] text-[var(--color-primary-foreground)] hover:bg-[var(--color-pink-500)] disabled:opacity-50 inline-flex items-center gap-2"
        >
          {busy ? <Loader2 size={14} className="animate-spin" /> : <Lock size={14} />}
          Lock
        </button>
      </div>
      {locked && (
        <p className="text-xs text-[var(--color-success)] flex items-start gap-1.5">
          <CheckCircle2 size={14} className="mt-0.5 shrink-0" />
          <span>Locked — only the agent can release you now.</span>
        </p>
      )}
      {error && (
        <p className="text-xs text-[var(--color-danger)] flex items-start gap-1.5">
          <AlertCircle size={14} className="mt-0.5 shrink-0" />
          <span className="break-words">{error}</span>
        </p>
      )}
    </section>
  );
}
