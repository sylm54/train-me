/**
 * Framework linter: validates the manifest, the setup script
 * (`base/agent_files/onboarding.js`) and the item types
 * (`item_types.json`), every feature container in base + parts
 * (routines/tasks/screens/programs as .js or .ts script files, store
 * entries), XML script reference/include trees,
 * `<clip>` sources, prompt embed/link checks, and the docs surface
 * (frontmatter contract, app-owned internal/ namespace). Exit code 1
 * when any error is reported.
 */

import { readdirSync, readFileSync, statSync, existsSync } from "fs";
import { join, relative, resolve } from "path";
import type { Diag, ParsedContainer } from "./validate";
import {
  taskHasGoal,
  validateItemTypes,
  validateOnboardingScript,
  validateProgram,
  validateRoutine,
  validateScreen,
  validateStore,
  validateTask,
} from "./validate";
import { clipSrcsInContent, includeSrcIsGlob, validateXml, wildcardMatch } from "./xml";

interface Report {
  errors: number;
  warnings: number;
}

function reportFile(rel: string, diags: Diag[], out: Report): void {
  if (diags.length === 0) return;
  const hasError = diags.some((d) => d.severity === "error");
  out.errors += diags.filter((d) => d.severity === "error").length;
  out.warnings += diags.filter((d) => d.severity === "warning").length;
  console.log(`\n${hasError ? "✖" : "⚠"} ${rel}`);
  for (const d of diags) {
    const loc = d.line ? `:${d.line}` : "";
    console.log(`  ${d.severity === "error" ? "error" : "warn "} ${loc} ${d.message}`);
  }
}

function readJson(path: string): unknown {
  return JSON.parse(readFileSync(path, "utf-8"));
}

function walk(dir: string, out: string[] = []): string[] {
  for (const entry of readdirSync(dir)) {
    const full = join(dir, entry);
    const st = statSync(full);
    if (st.isDirectory()) walk(full, out);
    else out.push(full);
  }
  return out;
}

/** Word budget for docs marked `inline: true` (always in the system prompt). */
const INLINE_DOC_WORD_LIMIT = 500;

/**
 * Minimal frontmatter reader for docs files: leading `---` block with flat
 * `key: value` lines. Mirrors the app's `parseFrontmatter` for the two keys
 * the `{{docs}}` surface cares about (`description`, `inline`).
 */
function parseDocFrontmatter(content: string): {
  description: string;
  inline: boolean;
  body: string;
} {
  const normalized = content.replaceAll("\r\n", "\n");
  if (!normalized.startsWith("---\n")) {
    return { description: "", inline: false, body: normalized };
  }
  const end = normalized.indexOf("\n---\n", 4);
  if (end < 0) {
    return { description: "", inline: false, body: normalized };
  }
  const yaml = normalized.slice(4, end);
  const body = normalized.slice(end + 5);
  let description = "";
  let inline = false;
  for (const line of yaml.split("\n")) {
    const m = line.match(/^([A-Za-z0-9_-]+)\s*:\s*(.*)$/);
    if (!m) continue;
    const key = m[1];
    let value = m[2].trim();
    const quoted = value.match(/^['"](.*)['"]$/);
    if (quoted) value = quoted[1];
    if (key === "description") description = value;
    if (key === "inline") inline = value === "true" || value === "True";
  }
  return { description, inline, body };
}

/**
 * Every part folder the package ships — top-level directories other than
 * `base` holding a `prompts/` or `agent_files/` folder (what the setup
 * script's `load` could copy). Ported from the app's `list_parts`.
 */
function partFolders(root: string): string[] {
  const parts: string[] = [];
  for (const entry of readdirSync(root)) {
    if (entry.startsWith(".") || entry === "base") continue;
    const dir = join(root, entry);
    if (!statSync(dir, { throwIfNoEntry: false })?.isDirectory()) continue;
    if (
      statSync(join(dir, "prompts"), { throwIfNoEntry: false })?.isDirectory() ||
      statSync(join(dir, "agent_files"), { throwIfNoEntry: false })?.isDirectory()
    ) {
      parts.push(entry);
    }
  }
  return parts.sort();
}

export function lint(rootArg: string): number {
  const root = resolve(rootArg);
  const out: Report = { errors: 0, warnings: 0 };
  console.log(`Linting framework at ${root}`);

  // ── manifest.json ──────────────────────────────────────────────────
  const manifestPath = join(root, "manifest.json");
  if (!existsSync(manifestPath)) {
    console.error(`✖ manifest.json is missing (required at the framework root)`);
    out.errors++;
  } else {
    const diags: Diag[] = [];
    try {
      const m = readJson(manifestPath) as Record<string, unknown>;
      for (const f of ["id", "name", "description", "version"]) {
        if (typeof m[f] !== "string" || !(m[f] as string)) {
          diags.push({ severity: "error", message: `missing required string field \`${f}\`` });
        }
      }
    } catch (e) {
      diags.push({ severity: "error", message: `invalid JSON: ${e}` });
    }
    reportFile("manifest.json", diags, out);
  }

  // ── the pre-script setup files are refused ────────────────────────
  // Part selection (`config.json`) and the questionnaire
  // (`onboarding.json`) moved into the onboarding script; the app refuses
  // a package carrying either at staging — without its config the package
  // would silently come down to base only.
  for (const legacy of ["config.json", "onboarding.json"]) {
    if (existsSync(join(root, legacy))) {
      reportFile(
        legacy,
        [
          {
            severity: "error",
            message:
              "built for an older app version — frameworks now ship an onboarding script " +
              "(base/agent_files/onboarding.js); move the setup into it and delete this file " +
              "(the app refuses to install the package while it is here)",
          },
        ],
        out,
      );
    }
  }

  // ── base/ + parts: containers + scripts + prompts ─────────────────
  const baseDir = join(root, "base");
  if (!statSync(baseDir, { throwIfNoEntry: false })?.isDirectory()) {
    console.error(`✖ base/ folder is missing (required)`);
    out.errors++;
  }
  const parts = ["base", ...partFolders(root)];
  const partSet = new Set(parts);
  const allScripts = new Set<string>(); // agent-files-relative xml refs
  const allTemplates = new Set<string>();
  const allPrograms = new Set<string>(); // `js` action targets

  // ── agent_files roots: references may resolve into any part the setup
  // script could load — so existence checks test every part.
  const agentRoots = parts
    .map((p) => join(root, p, "agent_files"))
    .filter((d) => statSync(d, { throwIfNoEntry: false })?.isDirectory());
  const existsInAnyPart = (rel: string) => agentRoots.some((r) => existsSync(join(r, rel)));

  // ── files bodies generate at runtime ────────────────────────────────
  // A `{{embed}}`/`{{include}}` target that a body writes with a LITERAL
  // path need not ship in the package: the setup script's `writePrompt`
  // (the profile it generates), any body's `writeText`/`appendText`. A
  // scan, not a parse — the same over-approximation the `.xml` discovery
  // uses — so a dynamic path is never exempt (ship that file instead).
  const generatedPrompts = new Set<string>();
  const generatedSandbox = new Set<string>();
  const stripDot = (p: string) =>
    p.replaceAll("\\", "/").replace(/^\.\//, "").replace(/^\/+/, "").trim();
  const collectGenerated = (content: string, setup: boolean) => {
    for (const m of content.matchAll(/\b(?:writeText|appendText)\(\s*["']([^"']+)["']/g)) {
      generatedSandbox.add(stripDot(m[1]!));
    }
    if (setup) {
      for (const m of content.matchAll(/\b(?:writePrompt|appendPrompt)\(\s*["']([^"']+)["']/g)) {
        generatedPrompts.add(stripDot(m[1]!));
      }
    }
  };
  const setupScripts = new Set(
    (["js", "ts"] as const).map((ext) => join(root, "base", "agent_files", `onboarding.${ext}`)),
  );
  for (const agentRoot of agentRoots) {
    for (const f of walk(agentRoot)) {
      if (setupScripts.has(f) || !/\.(js|ts)$/i.test(f)) continue;
      try {
        collectGenerated(readFileSync(f, "utf-8"), false);
      } catch {
        // unreadable now, reported where the container is validated
      }
    }
  }

  // ── base/agent_files: the setup script and the item types ─────────
  // `onboarding.js` (`.js` before `.ts`) is the framework's setup script:
  // the screen grammar (front matter + body), plus a static check that
  // the parts it loads by name exist — the app's staging parses the
  // script the same way and refuses the package when it is broken.
  const baseAgent = join(baseDir, "agent_files");
  if (statSync(baseAgent, { throwIfNoEntry: false })?.isDirectory()) {
    const scripts = (["js", "ts"] as const)
      .map((ext) => ({ ext, path: join(baseAgent, `onboarding.${ext}`) }))
      .filter((s) => existsSync(s.path));
    if (scripts.length > 1) {
      reportFile(
        "base/agent_files/onboarding.js",
        [
          {
            severity: "warning",
            message:
              "both onboarding.js and onboarding.ts exist — the app runs the `.js` one; delete the other",
          },
        ],
        out,
      );
    }
    for (const { ext, path } of scripts.slice(0, 1)) {
      const diags: Diag[] = [];
      let content = "";
      try {
        content = readFileSync(path, "utf-8");
        validateOnboardingScript(content, diags, ext);
        collectGenerated(content, true);
      } catch (e) {
        diags.push({ severity: "error", message: `unexpected error: ${e}` });
      }
      // `load("part")` / `unload("part")` with a literal name should name a
      // part the package ships. A scan, not a parse (the same
      // over-approximation the `.xml` discovery uses): only literal
      // arguments are looked at, and a call the script guards (`parts()`
      // says so) is fine at run time — so this is a warning, once per part;
      // the app's own error at run time lists what is available.
      const missingParts = new Set<string>();
      for (const m of content.matchAll(/\b(?:load|unload)\(\s*["']([^"']+)["']/g)) {
        if (!partSet.has(m[1]!)) missingParts.add(m[1]!);
      }
      for (const part of missingParts) {
        diags.push({
          severity: "warning",
          message:
            `loads part \`${part}\`, but ${part}/ is not a part folder ` +
            `(a top-level folder besides base/ holding prompts/ or agent_files/)`,
        });
      }
      reportFile(`base/agent_files/onboarding.${ext}`, diags, out);
    }

    const typesPath = join(baseAgent, "item_types.json");
    if (existsSync(typesPath)) {
      const diags: Diag[] = [];
      try {
        validateItemTypes(readJson(typesPath), diags);
      } catch (e) {
        diags.push({ severity: "error", message: `invalid JSON: ${e}` });
      }
      reportFile("base/agent_files/item_types.json", diags, out);
    }
  }

  for (const part of parts) {
    const agentDir = join(root, part, "agent_files");
    // A part may ship prompts alone. Its agent-files checks are skipped
    // below, but its prompts are still linted — they used to be skipped
    // with them.
    const hasAgentFiles =
      statSync(agentDir, { throwIfNoEntry: false })?.isDirectory() === true;

    // Containers: script files (`.js` verbatim, or `.ts` — TypeScript,
    // typechecked + stripped by the app's embedded compiler) under
    // routines/, tasks/, screens/ (stay-mounted UI surfaces), and js/
    // (programs). Walked recursively — nested subdirs validate like
    // top-level files. `store/` is JSON. The CLI parses front matter +
    // grammar only — body checking (.js module syntax here, .ts
    // typecheck in the app) mirrors the app validator's split.
    const containers: [string, (c: string, d: Diag[], e: ".js" | ".ts") => (ParsedContainer & { hasGoal?: boolean }) | null][] = [
      ["routines", validateRoutine],
      ["tasks", validateTask],
      ["screens", validateScreen],
      ["js", validateProgram],
    ];
    for (const [dir, validate] of containers) {
      const full = join(agentDir, dir);
      if (!statSync(full, { throwIfNoEntry: false })?.isDirectory()) continue;
      for (const f of walk(full).sort()) {
        const lower = f.toLowerCase();
        const matchedExt = ([".js", ".ts"] as const).find((ext) => lower.endsWith(ext));
        if (!matchedExt) continue;
        const diags: Diag[] = [];
        let parsed: (ParsedContainer & { hasGoal?: boolean }) | null = null;
        try {
          parsed = validate(readFileSync(f, "utf-8"), diags, matchedExt);
        } catch (e) {
          diags.push({ severity: "error", message: `unexpected error: ${e}` });
        }
        reportFile(relative(agentDir, f).replaceAll("\\", "/"), diags, out);
        if (parsed) {
          parsed.scripts.forEach((s) => allScripts.add(s));
          parsed.templates.forEach((t) => allTemplates.add(t));
          parsed.programs.forEach((p) => allPrograms.add(p));
        }
      }
    }
    const storeDir = join(agentDir, "store");
    if (statSync(storeDir, { throwIfNoEntry: false })?.isDirectory()) {
      for (const f of walk(storeDir).sort()) {
        if (!f.toLowerCase().endsWith(".json")) continue;
        const diags: Diag[] = [];
        let parsed: ParsedContainer | null = null;
        try {
          parsed = validateStore(readFileSync(f, "utf-8"), diags);
        } catch (e) {
          diags.push({ severity: "error", message: `unexpected error: ${e}` });
        }
        reportFile(relative(agentDir, f).replaceAll("\\", "/"), diags, out);
        if (parsed) {
          parsed.scripts.forEach((s) => allScripts.add(s));
          parsed.templates.forEach((t) => allTemplates.add(t));
          parsed.programs.forEach((p) => allPrograms.add(p));
        }
      }
    }

    // XML scripts: parse + semantic validation (port of tag_parser.rs),
    // plus `<clip src>` existence — clips resolve like includes (the
    // script's own directory first, then the agent root).
    for (const f of (hasAgentFiles ? walk(agentDir) : []).sort()) {
      if (!f.toLowerCase().endsWith(".xml")) continue;
      const diags: Diag[] = [];
      let content = "";
      try {
        content = readFileSync(f, "utf-8");
        diags.push(...validateXml(content));
      } catch (e) {
        diags.push({ severity: "error", message: `unexpected error: ${e}` });
      }
      const scriptDir = join(f, "..");
      for (const src of new Set(clipSrcsInContent(content))) {
        if (
          !existsSync(resolve(scriptDir, src)) &&
          !existsSync(join(agentDir, src))
        ) {
          diags.push({ severity: "error", message: `clip not found: ${src}` });
        }
      }
      reportFile(relative(root, f).replaceAll("\\", "/"), diags, out);
    }

    // Docs (the `{{docs}}` surface): frontmatter contract + app-owned
    // internal/ namespace.
    const docsDir = join(agentDir, "docs");
    if (statSync(docsDir, { throwIfNoEntry: false })?.isDirectory()) {
      for (const f of walk(docsDir).sort()) {
        if (!f.toLowerCase().endsWith(".md")) continue;
        const diags: Diag[] = [];
        const rel = relative(agentDir, f).replaceAll("\\", "/");
        if (rel.startsWith("docs/internal/")) {
          diags.push({
            severity: "error",
            message:
              "frameworks must not ship docs/internal/** — that namespace is app-owned and seeded at startup",
          });
        }
        const content = readFileSync(f, "utf-8");
        const fm = parseDocFrontmatter(content);
        if (!fm.description) {
          diags.push({
            severity: "error",
            message:
              "missing `description` frontmatter (it is shown in the {{docs}} index)",
          });
        }
        if (fm.inline) {
          const words = fm.body.trim().split(/\s+/).filter(Boolean).length;
          if (words > INLINE_DOC_WORD_LIMIT) {
            diags.push({
              severity: "warning",
              message: `\`inline: true\` body is ~${words} words — inline docs are always in the system prompt; keep them short (≤ ${INLINE_DOC_WORD_LIMIT} words)`,
            });
          }
        }
        reportFile(rel, diags, out);
      }
    }

    // Prompts: embeds + .md links + token estimate.
    const promptsDir = join(root, part, "prompts");
    if (statSync(promptsDir, { throwIfNoEntry: false })?.isDirectory()) {
      for (const f of walk(promptsDir)) {
        const diags: Diag[] = [];
        const content = readFileSync(f, "utf-8");
        const rel = relative(root, f);
        // Prompt directives — mirror the app's resolution exactly
        // (src/lib/prompts.ts): `{{embed}}`/`{{{embed}}}` resolve against
        // the prompt store (sibling prompts), `{{include}}` resolves
        // against agent_data (the sandbox). A target a body generates at
        // runtime (the setup script's `writePrompt`, a `writeText`) need
        // not ship — see `generatedPrompts`/`generatedSandbox`; nor must
        // the conventional USER.md.
        const relInStore = relative(promptsDir, join(f, "..")).replaceAll("\\", "/");
        for (const m of content.matchAll(/\{{2,3}embed\s+['"]([^'"]+)['"]\s*\}{2,3}/g)) {
          const target = resolve(join(f, ".."), m[1]!);
          const asShipped = stripDot(
            relInStore ? `${relInStore}/${m[1]!}` : m[1]!,
          );
          if (
            !existsSync(target) &&
            !generatedPrompts.has(asShipped) &&
            !generatedPrompts.has(stripDot(m[1]!))
          ) {
            diags.push({ severity: "error", message: `embed not found (prompt store): ${m[1]}` });
          }
        }
        for (const m of content.matchAll(/\{\{\s*include\s+['"]([^'"]+)['"]\s*\}\}/g)) {
          const rel = stripDot(m[1]!);
          if (rel === "USER.md" || generatedSandbox.has(rel)) continue;
          if (!existsInAnyPart(rel)) {
            diags.push({
              severity: "error",
              message: `include not found (agent_files): ${m[1]}`,
            });
          }
        }
        // Markdown links to in-app files (existence check, best-effort).
        for (const m of content.matchAll(/\[[^\]]*\]\(([^)\s]+)\)/g)) {
          const href = m[1]!;
          if (href.includes("://") || href.startsWith("#")) continue;
          if (/\.(md|xml|json)$/i.test(href.split("#")[0] ?? "")) {
            const target = join(agentDir, href.split("#")[0]!);
            if (!existsSync(target)) {
              diags.push({ severity: "error", message: `link target not found: ${href}` });
            }
          }
        }
        // Token estimate (words × 1.3 + chars × 0.05 heuristic).
        const tokens = Math.round(
          content.trim().split(/\s+/).filter(Boolean).length * 1.3 + content.length * 0.05,
        );
        if (tokens > 24_000) {
          diags.push({
            severity: "warning",
            message: `~${tokens} tokens (after embeds may exceed more) — consider splitting`,
          });
        }
        reportFile(rel, diags, out);
      }
    }
  }

  const refDiags: Diag[] = [];
  for (const script of allScripts) {
    if (!existsInAnyPart(script)) {
      refDiags.push({ severity: "error", message: `referenced script \`${script}\` does not exist` });
      continue;
    }
    // <include> walk for dangling/circular includes (globs expand to their
    // match list, mirroring the app's validators).
    for (const agentRoot of agentRoots) {
      const abs = join(agentRoot, script);
      if (!existsSync(abs)) continue;
      const visited = new Set<string>();
      const stack: string[] = [];
      /** Resolve one include src (plain or glob) from `containingPath`. */
      const expandInclude = (containingPath: string, src: string): string[] => {
        if (!includeSrcIsGlob(src)) {
          const rel = resolve(join(containingPath, ".."), src);
          const target = existsSync(rel) ? rel : join(agentRoot, src);
          return existsSync(target) ? [target] : [];
        }
        const sep = Math.max(src.lastIndexOf("/"), src.lastIndexOf("\\"));
        const dirPart = sep >= 0 ? src.slice(0, sep) : "";
        const pattern = sep >= 0 ? src.slice(sep + 1) : src;
        if (/[*?]/.test(dirPart)) {
          throw new Error(`wildcards in include \`${src}\` are only allowed in the file name`);
        }
        for (const base of [join(containingPath, ".."), agentRoot]) {
          const dir = resolve(base, dirPart);
          if (!existsSync(dir) || !statSync(dir).isDirectory()) continue;
          const matches = readdirSync(dir)
            .filter((n) => wildcardMatch(pattern, n))
            .map((n) => join(dir, n))
            .filter((p) => statSync(p).isFile())
            .sort();
          if (matches.length > 0) return matches;
        }
        return [];
      };
      const walkIncludes = (path: string) => {
        const norm = path.replaceAll("\\", "/");
        if (stack.includes(norm)) {
          refDiags.push({ severity: "error", message: `circular include in \`${script}\` at ${norm}` });
          return;
        }
        if (visited.has(norm)) return;
        visited.add(norm);
        stack.push(norm);
        const content = readFileSync(path, "utf-8");
        for (const m of content.matchAll(/<include\s+src\s*=\s*["']([^"']+)["']/g)) {
          const src = m[1]!;
          let targets: string[];
          try {
            targets = expandInclude(path, src);
          } catch (e) {
            refDiags.push({ severity: "error", message: `\`${script}\`: ${(e as Error).message}` });
            continue;
          }
          if (targets.length === 0) {
            refDiags.push({
              severity: "error",
              message: includeSrcIsGlob(src)
                ? `\`${script}\`: include matched no files: ${src}`
                : `\`${script}\`: include not found: ${src}`,
            });
            continue;
          }
          const isGlob = includeSrcIsGlob(src);
          for (const target of targets) {
            // A glob never includes the declaring script or an ancestor —
            // the app's renderer filters the same way, so no cycle is
            // possible through glob matches.
            if (isGlob && stack.includes(target.replaceAll("\\", "/"))) continue;
            walkIncludes(target);
          }
        }
        stack.pop();
      };
      walkIncludes(abs);
      break; // first part that has the script is enough
    }
  }
  for (const template of allTemplates) {
    // Bare names map to `tasks/<name>.js` (or the `.ts` sibling).
    const rel = template.endsWith(".js")
      ? template
      : existsInAnyPart(`tasks/${template}.ts`) && !existsInAnyPart(`tasks/${template}.js`)
        ? `tasks/${template}.ts`
        : `tasks/${template}.js`;
    const agentRoot = agentRoots.find((r) => existsSync(join(r, rel)));
    if (!agentRoot) {
      refDiags.push({
        severity: "error",
        message: `\`task\` action references \`${template}\`, but \`${rel}\` does not exist`,
      });
      continue;
    }
    // A `task` action on a GOAL template is an error: a file wears one
    // hat — goal templates are logged or run, never assigned (mirrors
    // the app's check_v2_refs).
    const diags: Diag[] = [];
    if (taskHasGoal(readFileSync(join(agentRoot, rel), "utf-8"), diags)) {
      refDiags.push({
        severity: "error",
        message:
          `\`task\` action references template \`${template}\`, but it is a goal template ` +
          `(\`goal:\` in its front-matter) — a file wears one hat; goal templates are logged ` +
          `or run, not assigned`,
      });
    }
    reportFile(relative(agentRoot, join(agentRoot, rel)).replaceAll("\\", "/"), diags, out);
  }
  for (const program of allPrograms) {
    if (!existsInAnyPart(program)) {
      refDiags.push({
        severity: "error",
        message: `\`js\` action references program \`${program}\`, but it does not exist`,
      });
    }
  }
  reportFile("(references)", refDiags, out);

  console.log(
    `\n${out.errors} error${out.errors === 1 ? "" : "s"}, ${out.warnings} warning${out.warnings === 1 ? "" : "s"}`,
  );
  return out.errors > 0 ? 1 : 0;
}
