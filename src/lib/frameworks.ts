/**
 * Framework staging, install and setup helpers, shared by onboarding and
 * Settings.
 *
 * A framework is a ZIP with the layout:
 *
 *   manifest.json                 (identity + version + merge globs)
 *   base/{prompts,agent_files}/   (always installed)
 *   base/agent_files/onboarding.js|.ts   (optional: the setup script)
 *   <part>/{prompts,agent_files}/ (loaded by the setup script)
 *
 * The app installs the base, then hands the rest to the framework's own
 * onboarding script: it asks the user whatever it wants through the
 * ordinary widgets, loads the parts they chose (`tm:setup.load`), and
 * writes the answers into prompt files. So the flow is:
 *
 *   1. stage    — download/extract/validate the framework (no writes to
 *                 the live data folders).
 *   2. install  — merge the base (plus the parts an earlier setup loaded,
 *                 on an update) into prompts/ + agent_data/, and keep the
 *                 package for the setup script.
 *   3. setup    — when the install result says `setup`, start the script
 *                 and host it on a Stage.
 *
 * This module wraps the Tauri commands for all three plus the
 * update-channel check and the installed-framework queries.
 */

import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";

// ── Identity (from manifest.json) ─────────────────────────────────────────

/** The subset of the manifest we surface to the UI. */
export interface FrameworkManifest {
  id: string;
  name: string;
  description: string;
  version: string;
}

/** One part the setup script loaded beyond `base/`, and the glob its
 *  copy was narrowed to (`null`/absent for a whole part). */
export interface LoadedPart {
  part: string;
  filter?: string | null;
}

// ── Staging / install / setup result shapes ───────────────────────────────

/** A framework parsed and held in the staging area, ready to install. */
export interface StagedFramework {
  manifest: FrameworkManifest;
  /** Update-channel URL this was staged from ("" for a local-ZIP stage). */
  sourceUrl: string;
  /** The package ships an onboarding script: setup follows the install. */
  hasSetup: boolean;
}

/** Result returned by the install command. */
export interface ImportResult {
  kind: string;
  id: string;
  name: string;
  description: string;
  version: string;
  prompts_files: number;
  agent_files: number;
  preserved: number;
  removed: number;
  pruned: number;
  updated: boolean;
  /** The installed framework ships an onboarding script — run it
   *  (`startSetupScript`) to finish the setup. */
  setup: boolean;
  note: string | null;
}

/** Identity + version + provenance of the currently installed framework. */
export interface InstalledFramework {
  id: string;
  name: string;
  description: string;
  version: string;
  installed_at: string;
  /** Update-channel URL this framework was installed from ("" if local). */
  source_url: string;
  /** The parts the setup script loaded beyond the base. */
  parts: LoadedPart[];
}

/** What `start_setup_script` returns — the run to host on a Stage. */
export interface SetupStart {
  run_id: string;
  title: string;
  kind: string;
}

// ── Update channel ────────────────────────────────────────────────────────

/** Shape of the index document published at the framework's source URL. */
export interface FrameworkIndex {
  version: string;
  url: string;
  sha256: string | null;
  description: string;
  /** Optional display name; falls back to the manifest name if absent. */
  name: string | null;
  min_app_version: string | null;
}

/** Outcome of an update check against the channel. */
export interface UpdateCheck {
  update_available: boolean;
  current: InstalledFramework | null;
  latest_version: string;
  latest_description: string;
  url: string;
}

/** Payload of the `framework-download-progress` event: bytes so far / total. */
export interface FrameworkDownloadProgress {
  downloaded: number;
  total: number;
}

// ── Predefined gallery ────────────────────────────────────────────────────

/**
 * Frameworks offered as one-click picks in onboarding / Settings. Each entry
 * is an update-channel index URL (see FRAMEWORKS.md). The name + description
 * are fetched from the index at render time.
 */
export const PREDEFINED_FRAMEWORKS: { url: string }[] = [
  { url: "https://github.com/sylm54/sissify-me/releases/download/stable/index.json" },
];

/**
 * Fetch the index at `url` (used to show a framework's name/description in
 * the gallery before staging). Returns a minimal info blob or null on error.
 */
export async function fetchFrameworkInfo(
  url: string,
): Promise<{ name: string; description: string; version: string } | null> {
  try {
    const json = await invoke<FrameworkIndex>("fetch_framework_index", { url });
    return {
      name: json.name ?? "Framework",
      description: json.description ?? "",
      version: json.version ?? "",
    };
  } catch {
    return null;
  }
}

// ── Stage commands ────────────────────────────────────────────────────────

/**
 * Stage a framework from an update-channel index URL. Fetches the index,
 * downloads + verifies the ZIP (streaming progress to `onProgress`), and
 * extracts + validates it into the staging area. No writes to the live
 * data folders. Throws on network / validation errors (callers surface
 * the message).
 */
export async function stageFromUrl(
  url: string,
  onProgress?: (p: FrameworkDownloadProgress) => void,
): Promise<StagedFramework> {
  let unlisten: UnlistenFn | null = null;
  try {
    if (onProgress) {
      unlisten = await listen<FrameworkDownloadProgress>(
        "framework-download-progress",
        (e) => onProgress(e.payload),
      );
    }
    return await invoke<StagedFramework>("stage_framework_from_url", { url });
  } finally {
    if (unlisten) unlisten();
  }
}

/**
 * Prompt for a local framework ZIP, then stage it. Returns the staged
 * framework, or `null` if the user cancelled the file dialog.
 */
export async function stageFromFile(): Promise<StagedFramework | null> {
  return invoke<StagedFramework | null>("stage_framework_from_file");
}

/**
 * Re-read the currently staged framework, or `null` if nothing is staged
 * (lets the UI resume an interrupted install without re-downloading).
 */
export async function getStaged(): Promise<StagedFramework | null> {
  try {
    return await invoke<StagedFramework | null>("get_staged_framework");
  } catch {
    return null;
  }
}

// ── Install / discard commands ────────────────────────────────────────────

/**
 * Install the currently staged framework: the base lands (plus the parts
 * an earlier setup loaded, on an update) and the package is kept for the
 * setup script. Returns the import result — its `setup` says whether the
 * onboarding script should run next.
 */
export async function installStaged(): Promise<ImportResult> {
  return invoke<ImportResult>("install_staged_framework");
}

/** Discard anything currently staged. */
export async function discardStaged(): Promise<void> {
  await invoke("discard_staged_framework");
}

// ── Setup script ──────────────────────────────────────────────────────────

/**
 * Start the installed framework's onboarding script (`onboarding.js` at
 * the sandbox root). The returned run id hosts a Stage like any other
 * script; the run settles on its own when the script exits.
 */
export function startSetupScript(): Promise<SetupStart> {
  return invoke<SetupStart>("start_setup_script");
}

/** Whether the installed framework ships an onboarding script. */
export async function setupScriptAvailable(): Promise<boolean> {
  try {
    return await invoke<boolean>("setup_script_available");
  } catch {
    return false;
  }
}

// ── Installed-framework queries ───────────────────────────────────────────

/** Whether a framework has been installed (an installed record exists). */
export async function isFrameworkInstalled(): Promise<boolean> {
  try {
    return await invoke<boolean>("framework_installed");
  } catch {
    return false;
  }
}

/** The currently installed framework, or `null` if none. */
export async function getInstalledFramework(): Promise<InstalledFramework | null> {
  try {
    return await invoke<InstalledFramework | null>("get_installed_framework");
  } catch {
    return null;
  }
}

/**
 * Check the framework update channel at `url`. Returns whether a newer
 * version is available, plus the installed and latest versions. Throws on
 * network / parse errors.
 */
export async function checkFrameworkUpdate(url: string): Promise<UpdateCheck> {
  return invoke<UpdateCheck>("check_framework_update", { url });
}

// ── Formatting helpers ────────────────────────────────────────────────────

/**
 * Human-readable summary of an [`ImportResult`].
 * Returns the note (if any) on a second line for muted display.
 */
export function summarizeImportResult(r: ImportResult): {
  main: string;
  detail: string | null;
} {
  const parts: string[] = [];
  parts.push(
    `${r.updated ? "Updated" : "Installed"} ${r.name} ${r.version}: ${r.prompts_files} prompt file(s), ${r.agent_files} agent file(s).`,
  );
  const extras: string[] = [];
  if (r.preserved > 0) extras.push(`${r.preserved} preserved`);
  if (r.removed > 0) extras.push(`${r.removed} removed`);
  if (r.pruned > 0) extras.push(`${r.pruned} pruned`);
  if (extras.length) parts.push(extras.join(", ") + ".");
  return { main: parts.join(" "), detail: r.note };
}

/** The parts a framework has loaded, as a short human list (`rules,
 *  hypnos (hard/**)`) — empty string when there are none. */
export function summarizeParts(parts: LoadedPart[]): string {
  return parts
    .map((p) => (p.filter ? `${p.part} (${p.filter})` : p.part))
    .join(", ");
}

/** Format a byte count as a human-readable string. */
export function formatBytes(n: number): string {
  if (n < 1024) return `${n} B`;
  if (n < 1024 * 1024) return `${(n / 1024).toFixed(0)} KB`;
  if (n < 1024 * 1024 * 1024) return `${(n / (1024 * 1024)).toFixed(1)} MB`;
  return `${(n / (1024 * 1024 * 1024)).toFixed(2)} GB`;
}
