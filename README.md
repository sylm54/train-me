# train-me framework CLI

Lint and package [train-me](https://github.com/sylm54/train-me) frameworks.

Published as the repo's `framework-cli` branch (no package manager supports subpath git deps, so CI keeps a root-level copy there):

```
npm i -D github:sylm54/train-me#framework-cli   # or pnpm/bun add -d
bunx tm-framework lint      # validate everything; exit 1 on errors
bunx tm-framework package   # build dist/<id>.zip + dist/index.json
```

- **lint** — manifest/config/onboarding schemas, the full feature
  grammar (routines/tasks/screens/programs as `.js` orchestration
  scripts: comment front-matter + module bodies — `.ts` bodies are
  typechecked and stripped by the app; store entries), the audio-only
  TTS tag set (`clip`/`zone`/`mark`; removed tags are errors), referenced
  XML scripts with `<include>` cycle detection, `<clip>` sources,
  task-template references (goal templates can't be assigned), `js`
  action program references, prompt embed/include/link resolution, token
  estimates.
- **package** — zips the framework (flat root: `manifest.json`,
  `onboarding.json`, `base/` + parts) and writes the update-channel
  `index.json` (`version`/`url`/`sha256`/`description`/`min_app_version`).

The validators mirror train-me's canonical Rust parser
(`src-tauri/src/format.rs`, spec: `FORMAT.md`); the in-app
`validate_files` tool remains authoritative. Requires [Bun](https://bun.sh).
