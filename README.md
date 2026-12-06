# train-me framework CLI

Lint and package [train-me](https://github.com/sylm54/train-me) frameworks.

Published as the repo's `framework-cli` branch (no package manager supports subpath git deps, so CI keeps a root-level copy there):

```
npm i -D github:sylm54/train-me#framework-cli   # or pnpm/bun add -d
bunx tm-framework lint      # validate everything; exit 1 on errors
bunx tm-framework package   # build dist/<id>.zip + dist/index.json
```

- **lint** — the manifest; the framework's **setup script**
  (`base/agent_files/onboarding.js` or `.ts`: a `title`-only front-matter
  block and a valid module body, like a screen — plus a warning for a part
  it loads by name that the package does not ship); the **item types**
  (`base/agent_files/item_types.json`: ids, field kinds, parent links);
  the full feature grammar in `base/` and every part (routines/tasks/
  screens/programs as `.js` orchestration scripts: comment front-matter +
  module bodies — `.ts` bodies are typechecked and stripped by the app;
  store entries), the audio-only TTS tag set (`clip`/`zone`/`mark`; removed
  tags are errors), referenced XML scripts with `<include>` cycle
  detection, `<clip>` sources, task-template references (goal templates
  can't be assigned), `js` action program references, prompt
  embed/include/link resolution (a target a body writes with a literal
  path — the setup script's `writePrompt`, a `writeText` — need not ship),
  token estimates. The pre-script setup files (`config.json`,
  `onboarding.json`) are errors: the app refuses such a package.
- **package** — zips the framework (flat root: `manifest.json`, `base/` +
  parts) and writes the update-channel `index.json`
  (`version`/`url`/`sha256`/`description`/`min_app_version`). Refuses a
  root that still carries `config.json` or `onboarding.json`.

The validators mirror train-me's canonical Rust parsers
(`src-tauri/src/format.rs`, `src-tauri/src/item_types.rs`; spec:
`FORMAT.md` and `FRAMEWORKS.md` in the train-me repo); the in-app
`validate_files` tool remains authoritative. Requires [Bun](https://bun.sh).

## Developing the CLI

```
bun test          # src/*.test.ts
bun src/cli.ts lint <framework-dir>
```
