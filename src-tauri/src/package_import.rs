//! Framework import: extract a framework ZIP into the app's data
//! directories, honouring the mandatory [`package_manifest::Manifest`].
//!
//! A framework ZIP has the layout:
//!
//! ```text
//! manifest.json          (required) identity + version + merge globs
//! base/
//!   prompts/             → <data_dir>/prompts/        (prompt store)
//!   agent_files/         → <data_dir>/agent_data/     (sandbox root)
//!   agent_files/onboarding.js|.ts   (optional) the setup script
//! <partA>/
//!   prompts/             → … (only once the setup script loads the part)
//!   agent_files/         → …
//! <partB>/ …
//! ```
//!
//! `base/` is always installed. Every other part folder is the onboarding
//! script's call: it starts right after the base install and loads what
//! the user chose through `tm:setup.load(part, filter?)` — the same merge
//! this module performs, optionally limited to the files a
//! destination-relative glob selects. What was loaded is recorded on the
//! installed-framework record as [`LoadedPart`] entries, and an update
//! re-applies exactly those before the script runs again. Manifest globs
//! (`owned_files` / `preserve` / `remove`) are matched against
//! destination-relative paths, exactly as before.
//!
//! ## Pipeline
//!
//! 1. **Stage** ([`stage_to_persistent`]): extract the ZIP into the
//!    staging dir, parse the manifest, validate the setup script. No
//!    writes to the live data folders.
//! 2. **Install** ([`install_framework`]): run cleanup (`remove` +
//!    `owned_files` pruning on update), merge `base/` + the previously
//!    loaded parts into prompts/ + agent_data/ (honouring `preserve`), and
//!    write the installed-framework record. The staged package then moves
//!    to [`installed_pkg_dir`]: the setup script's `load`/`unload` read
//!    parts from it, now and on every later "run setup again".

use std::collections::HashSet;
use std::fs;
use std::io::{self, Cursor, Read, Seek};
use std::path::{Path, PathBuf};
use std::time::Instant;

use serde::Serialize;
use tauri::{AppHandle, Emitter, State};

use crate::package_manifest::{
    self, cleanup_before_merge, installed_from_manifest, write_installed_framework, Cleanup,
    GlobSet, LoadedPart, Manifest, MergeRoots,
};
use crate::AppState;

/// Result returned by the install command.
#[derive(Serialize, Clone, Debug)]
pub struct ImportResult {
    /// Always `"framework"` (kept for API compatibility with the old shape).
    pub kind: String,
    /// Manifest identity of the installed framework.
    pub id: String,
    pub name: String,
    pub description: String,
    pub version: String,
    /// Number of files copied to `prompts/`.
    pub prompts_files: usize,
    /// Number of files copied into the agent area.
    pub agent_files: usize,
    /// Number of existing files left untouched because a `preserve` glob
    /// matched them (user content protected from overwrite).
    pub preserved: usize,
    /// Files deleted by explicit `remove` globs.
    pub removed: usize,
    /// Files deleted by `owned_files` pruning (owned + absent from new ZIP).
    pub pruned: usize,
    /// Whether this install was an update (same framework id already
    /// installed) or a fresh install.
    pub updated: bool,
    /// The installed framework ships an onboarding script — it has not
    /// run for this install yet; start it (`crate::setup::start_setup_script`).
    pub setup: bool,
    /// Optional human-readable note.
    pub note: Option<String>,
}

/// The framework identity surfaced to the UI after staging (so the
/// install step can say what it will install before anything is written).
#[derive(Serialize, Clone, Debug)]
pub struct StagedFramework {
    pub manifest: Manifest,
    /// Update-channel URL this was staged from ("" for a local-ZIP stage).
    pub source_url: String,
    /// The package ships an onboarding script (`base/agent_files/onboarding.js|.ts`).
    pub has_setup: bool,
}

// ---------------------------------------------------------------------------
// Part names, filters, and the merge primitives the install and
// `tm:setup` share
// ---------------------------------------------------------------------------

/// A loadable part name: one folder name (no separators, not `.`/`..`,
/// not hidden) other than `base`, which is always installed.
pub(crate) fn is_part_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && name != "base"
        && !name.contains(['/', '\\'])
        && !name.starts_with('.')
        && name.trim() == name
}

/// Compile a part filter — a destination-relative glob in the manifest's
/// glob language (`rules/*.md`, `prompts/*.md`, `hypnos/**`); [`filter_keeps`]
/// says how it routes between a part's two folders. `None` for no filter.
pub(crate) fn compile_filter(filter: Option<&str>) -> Result<Option<GlobSet>, String> {
    let Some(filter) = normalize_filter(filter) else {
        return Ok(None);
    };
    let set = GlobSet::new(&[filter.clone()]);
    if set.is_empty() {
        return Err(format!("`{filter}` is not a valid glob"));
    }
    Ok(Some(set))
}

/// The canonical spelling of a part filter (trimmed, a leading `./`
/// dropped) — what [`compile_filter`] matches and what loaded-part
/// records and `loaded()`/`unload` compare. `None` for no filter.
pub(crate) fn normalize_filter(filter: Option<&str>) -> Option<String> {
    let filter = filter.map(str::trim).filter(|f| !f.is_empty())?;
    Some(filter.strip_prefix("./").unwrap_or(filter).to_string())
}

/// Every part folder a package ships — top-level directories other than
/// `base` holding a `prompts/` or `agent_files/` folder (what `load`
/// could copy), sorted. Hidden folders (`.git` & co.) never count.
pub(crate) fn list_parts(pkg_root: &Path) -> Vec<String> {
    let Ok(entries) = fs::read_dir(pkg_root) else {
        return Vec::new();
    };
    let mut parts: Vec<String> = entries
        .flatten()
        .filter(|entry| entry.path().is_dir())
        .map(|entry| entry.file_name().to_string_lossy().to_string())
        .filter(|name| is_part_name(name))
        .filter(|name| {
            let dir = pkg_root.join(name);
            dir.join("prompts").is_dir() || dir.join("agent_files").is_dir()
        })
        .collect();
    parts.sort();
    parts
}

/// Whether a compiled filter keeps the file at dest-relative `rel` of a
/// part. A filter names a path inside the part, so it matches the file's
/// own path in either folder — and, with the folder's prefix spelled out
/// (`prompts/<rel>`, `agent_files/<rel>`), that folder alone.
pub(crate) fn filter_keeps(filter: Option<&GlobSet>, is_prompt: bool, rel: &str) -> bool {
    match filter {
        None => true,
        Some(set) => {
            let prefixed = if is_prompt {
                format!("prompts/{rel}")
            } else {
                format!("agent_files/{rel}")
            };
            set.matches(rel) || set.matches(&prefixed)
        }
    }
}

/// The manifest's spelling of a dest-relative file path: prompt-store
/// files carry the `prompts/` prefix, sandbox files none.
pub(crate) fn glob_key(is_prompt: bool, rel: &str) -> String {
    if is_prompt {
        format!("prompts/{rel}")
    } else {
        rel.to_string()
    }
}

/// Every regular file under `dir` as forward-slash relative paths, in
/// sorted order (merges and provider scans stay deterministic).
/// Symlinks are skipped — never followed across the trust boundary an
/// imported archive is.
fn walk_rels(dir: &Path, rel: &str, out: &mut Vec<String>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<_> = entries.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let Ok(meta) = entry.file_type() else { continue };
        let name = entry.file_name().to_string_lossy().to_string();
        let child = if rel.is_empty() {
            name
        } else {
            format!("{rel}/{name}")
        };
        if meta.is_dir() {
            walk_rels(&entry.path(), &child, out);
        } else if meta.is_file() {
            out.push(child);
        }
    }
}

/// Every file a part folder of `pkg_root` ships: `(is_prompt, rel)`,
/// unfiltered. `base` is addressed the same way as any other part.
pub(crate) fn part_rels(pkg_root: &Path, part: &str) -> Vec<(bool, String)> {
    let dir = pkg_root.join(part);
    let mut out = Vec::new();
    let mut rels = Vec::new();
    walk_rels(&dir.join("prompts"), "", &mut rels);
    out.extend(rels.drain(..).map(|rel| (true, rel)));
    walk_rels(&dir.join("agent_files"), "", &mut rels);
    out.extend(rels.drain(..).map(|rel| (false, rel)));
    out
}

/// Merge `src` into `dest`, overwriting files that already exist unless
/// a `preserve` glob matches them. `is_prompt` selects the manifest
/// spelling of each file (`prompts/<rel>` or `<rel>`) the preserve globs
/// are tested against; `keep` receives the bare dest-relative path and
/// rejects files the copy skips. Parent directories are created only
/// when a file is actually written, so a filtered merge never litters the
/// destination with empty folders. Returns `(files_copied, files_preserved)`.
pub(crate) fn merge_dir(
    src: &Path,
    dest: &Path,
    is_prompt: bool,
    preserve: &GlobSet,
    keep: &dyn Fn(&str) -> bool,
) -> io::Result<(usize, usize)> {
    if !src.is_dir() {
        return Ok((0, 0));
    }
    let mut rels = Vec::new();
    walk_rels(src, "", &mut rels);
    let mut copied = 0usize;
    let mut preserved = 0usize;
    for rel in rels {
        if !keep(&rel) {
            continue;
        }
        let to = dest.join(&rel);
        if to.exists() && !preserve.is_empty() && preserve.matches(&glob_key(is_prompt, &rel)) {
            preserved += 1;
            continue;
        }
        if let Some(parent) = to.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::copy(src.join(&rel), &to)?;
        copied += 1;
    }
    Ok((copied, preserved))
}

/// What a [`merge_part`] copy did — the shape `tm:setup.load` resolves
/// with (`{ prompts, agentFiles, preserved }`).
#[derive(Debug, Clone, Copy, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Merged {
    pub prompts: usize,
    pub agent_files: usize,
    /// Files left untouched because a `preserve` glob matched them.
    pub preserved: usize,
}

/// Merge one part of the package (folder + optional filter) into the live
/// roots — where the install's part pass and `tm:setup.load` both land.
pub(crate) fn merge_part(
    pkg_root: &Path,
    part: &LoadedPart,
    prompts_root: &Path,
    agent_root: &Path,
    preserve: &GlobSet,
) -> io::Result<Merged> {
    let filter = compile_filter(part.filter.as_deref()).map_err(io::Error::other)?;
    let part_dir = pkg_root.join(&part.part);
    let (prompts, prompts_preserved) = merge_dir(
        &part_dir.join("prompts"),
        prompts_root,
        true,
        preserve,
        &|rel| filter_keeps(filter.as_ref(), true, rel),
    )?;
    let (agent, agent_preserved) = merge_dir(
        &part_dir.join("agent_files"),
        agent_root,
        false,
        preserve,
        &|rel| filter_keeps(filter.as_ref(), false, rel),
    )?;
    Ok(Merged {
        prompts,
        agent_files: agent,
        preserved: prompts_preserved + agent_preserved,
    })
}

/// What [`unmerge_part`] took away.
#[derive(Debug, Clone, Copy, Default)]
pub struct Unmerged {
    /// Prompt-store files deleted (not restored from another provider).
    pub prompts: usize,
    /// Sandbox files deleted (not restored from another provider).
    pub agent_files: usize,
}

/// Take loaded entries back out of the live roots (`tm:setup.unload`).
///
/// Every file the `removed` entries provide — within their filters — loses
/// that provider: `base` and the `remaining` entries (in load order, so
/// the latest load wins, as at install time) are checked for one that
/// still ships the file, and its copy is restored over the dest file; a
/// file nobody else provides is deleted. Files matching a `preserve` glob
/// are never touched (user content). The part folders are read from
/// `pkg_root`.
pub(crate) fn unmerge_part(
    pkg_root: &Path,
    removed: &[LoadedPart],
    remaining: &[LoadedPart],
    prompts_root: &Path,
    agent_root: &Path,
    preserve: &GlobSet,
) -> io::Result<Unmerged> {
    let provides = |entry: &LoadedPart, is_prompt: bool, rel: &str| -> Option<PathBuf> {
        let filter = compile_filter(entry.filter.as_deref()).ok().flatten();
        if !filter_keeps(filter.as_ref(), is_prompt, rel) {
            return None;
        }
        let file = pkg_root
            .join(&entry.part)
            .join(if is_prompt { "prompts" } else { "agent_files" })
            .join(rel);
        file.is_file().then_some(file)
    };

    let mut candidates = Vec::new();
    for entry in removed {
        candidates.extend(
            part_rels(pkg_root, &entry.part)
                .into_iter()
                .filter(|(is_prompt, rel)| {
                    compile_filter(entry.filter.as_deref())
                        .map(|f| filter_keeps(f.as_ref(), *is_prompt, rel))
                        .unwrap_or(true)
                }),
        );
    }

    let mut out = Unmerged::default();
    for (is_prompt, rel) in candidates {
        if !preserve.is_empty() && preserve.matches(&glob_key(is_prompt, &rel)) {
            continue;
        }
        // The next provider down the stack, base first.
        let mut restore = provides(
            &LoadedPart {
                part: "base".into(),
                filter: None,
            },
            is_prompt,
            &rel,
        );
        for entry in remaining {
            if let Some(file) = provides(entry, is_prompt, &rel) {
                restore = Some(file);
            }
        }
        let dest = (if is_prompt { prompts_root } else { agent_root }).join(&rel);
        match restore {
            Some(src) if dest.is_file() => {
                fs::copy(src, &dest)?;
            }
            None if dest.is_file() => {
                fs::remove_file(&dest)?;
                if is_prompt {
                    out.prompts += 1;
                } else {
                    out.agent_files += 1;
                }
            }
            _ => {}
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Install (merge base + loaded parts into live dirs)
// ---------------------------------------------------------------------------

/// Install a framework from an already-extracted package root. Runs
/// cleanup (`remove` + `owned_files` pruning on update), merges `base/` +
/// the previously loaded parts into the prompt store + agent sandbox
/// (honouring `preserve`), and returns the import result.
///
/// `parts` is the previous installed record's part list (same framework
/// id): what the setup script loaded so far, re-applied so an update
/// never drops the user's selection. Entries the new package no longer
/// ships are skipped — and left off the new record. A fresh install
/// passes `[]`: base lands, then the setup script loads the rest.
///
/// `source_url` is saved into the installed record so update checks work
/// later. `data_dir` = `<app_data>`, `agent_root` = `<app_data>/agent_data`,
/// `prompts_root` = `<app_data>/prompts`.
pub(crate) fn install_framework(
    pkg_root: &Path,
    source_url: &str,
    manifest: &Manifest,
    parts: &[LoadedPart],
    data_dir: &Path,
    agent_root: &Path,
    prompts_root: &Path,
) -> Result<ImportResult, String> {
    let bt0 = Instant::now();

    let base_dir = pkg_root.join("base");
    if !base_dir.is_dir() {
        return Err(
            "Framework ZIP is missing a 'base/' folder. The new layout requires \
             base/prompts/ and/or base/agent_files/."
                .into(),
        );
    }

    // Detect update vs fresh install. An update is one with the same
    // manifest id already present.
    let installed = package_manifest::read_installed_framework(data_dir);
    let is_update = installed
        .as_ref()
        .map(|i| i.id == manifest.id)
        .unwrap_or(false);

    // The parts this install lays down beyond base: the previously
    // loaded ones the package still ships (last-wins order kept).
    let mut applied: Vec<LoadedPart> = Vec::new();
    for part in parts {
        if is_part_name(&part.part) && pkg_root.join(&part.part).is_dir() && !applied.contains(part)
        {
            applied.push(part.clone());
        }
    }

    // Pre-merge cleanup: apply `remove` globs always, and `owned_files`
    // pruning on a same-id update. The set of incoming rels is what this
    // install lays down — base plus the kept parts, filters honoured (a
    // file a narrower filter no longer selects counts as absent).
    let mut new_rels: HashSet<String> = HashSet::new();
    for (is_prompt, rel) in part_rels(pkg_root, "base") {
        new_rels.insert(glob_key(is_prompt, &rel));
    }
    for part in &applied {
        let filter = compile_filter(part.filter.as_deref())?;
        for (is_prompt, rel) in part_rels(pkg_root, &part.part) {
            if filter_keeps(filter.as_ref(), is_prompt, &rel) {
                new_rels.insert(glob_key(is_prompt, &rel));
            }
        }
    }
    let roots = MergeRoots {
        prompts_root,
        content_root: agent_root,
    };
    let Cleanup { removed, pruned } =
        cleanup_before_merge(&roots, manifest, is_update, &new_rels);
    log::info!(
        "[install] cleanup: removed={}, pruned={}",
        removed,
        pruned
    );

    // Merge with `preserve` honoured. Preserve globs are destination-root
    // relative, matched against the same forward-slash rels.
    let preserve = GlobSet::new(&manifest.preserve);
    let mut preserved = 0usize;
    let mut prompts_files = 0usize;
    let mut agent_files = 0usize;

    // Base first, then the loaded parts in order (last-wins on a file
    // more than one ships, which base-then-parts gives us).
    let mut providers: Vec<LoadedPart> = vec![LoadedPart {
        part: "base".into(),
        filter: None,
    }];
    providers.extend(applied.iter().cloned());
    for part in &providers {
        let part_dir = pkg_root.join(&part.part);
        let filter = compile_filter(part.filter.as_deref())?;
        if part_dir.join("prompts").is_dir() {
            let (n, p) = merge_dir(
                &part_dir.join("prompts"),
                prompts_root,
                true,
                &preserve,
                &|rel| filter_keeps(filter.as_ref(), true, rel),
            )
            .map_err(|e| format!("Failed to copy prompts ({}): {}", part.part, e))?;
            prompts_files += n;
            preserved += p;
        }
        if part_dir.join("agent_files").is_dir() {
            let (n, p) = merge_dir(
                &part_dir.join("agent_files"),
                agent_root,
                false,
                &preserve,
                &|rel| filter_keeps(filter.as_ref(), false, rel),
            )
            .map_err(|e| format!("Failed to copy agent_files ({}): {}", part.part, e))?;
            agent_files += n;
            preserved += p;
        }
    }

    log::info!(
        "[install] merge ({} parts): prompts={}, agent={}, preserved={}",
        applied.len() + 1,
        prompts_files,
        agent_files,
        preserved
    );
    log::info!("[install] took {:.2}s", bt0.elapsed().as_secs_f64());

    // The setup script ships in base and lands with it. An update whose
    // package no longer has one must not leave the previous script
    // behind — it would keep running a flow the framework dropped.
    let setup = crate::setup::has_setup_script(pkg_root);
    if !setup {
        crate::setup::remove_installed_scripts(agent_root);
    }

    let record = installed_from_manifest(manifest, source_url, &applied);
    write_installed_framework(data_dir, &record)?;

    Ok(ImportResult {
        kind: "framework".to_string(),
        id: manifest.id.clone(),
        name: manifest.name.clone(),
        description: manifest.description.clone(),
        version: manifest.version.clone(),
        prompts_files,
        agent_files,
        preserved,
        removed,
        pruned,
        updated: is_update,
        setup,
        note: None,
    })
}

// ---------------------------------------------------------------------------
// Staging helpers shared with commands
// ---------------------------------------------------------------------------

/// Where the installed framework's extracted package is kept
/// (`<data_dir>/framework_pkg`): the setup script's `load`/`unload` read
/// part folders from it, on the first run and on every "run setup again".
pub(crate) fn installed_pkg_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("framework_pkg")
}

/// Move the freshly installed package from staging to
/// [`installed_pkg_dir`], replacing the previous one. A rename that
/// fails (another volume, a locked file) falls back to a copy. Staging is
/// left empty either way.
pub(crate) fn keep_installed_package(staging_dir: &Path, pkg_dir: &Path) -> Result<(), String> {
    // Park the previous package beside the target so the new one lands
    // on a clean path, then drop the old tree.
    let old = pkg_dir.with_file_name("framework_pkg.old");
    let _ = fs::remove_dir_all(&old);
    if pkg_dir.exists() {
        fs::rename(pkg_dir, &old)
            .map_err(|e| format!("Could not replace the kept framework package: {e}"))?;
    }
    let moved = fs::rename(staging_dir, pkg_dir).or_else(|_| {
        copy_dir(staging_dir, pkg_dir)?;
        fs::remove_dir_all(staging_dir)?;
        Ok::<(), io::Error>(())
    });
    let _ = fs::remove_dir_all(&old);
    moved.map_err(|e| format!("Could not keep the framework package for setup: {e}"))?;
    if let Some(parent) = pkg_dir.parent() {
        let _ = fs::create_dir_all(parent);
    }
    fs::create_dir_all(staging_dir).ok();
    Ok(())
}

// ---------------------------------------------------------------------------
// ZIP input + extraction
// ---------------------------------------------------------------------------

/// Open the picked ZIP for reading, returning a seekable reader.
///
/// A `content://` URI (returned by the Android file picker) is fully read
/// into memory via the Android-aware FS plugin and wrapped in a `Cursor`.
/// Any other value is treated as a regular filesystem path.
pub(crate) async fn open_zip(app: &AppHandle, zip_path: &str) -> Result<ZipInput, String> {
    if zip_path.starts_with("content://") {
        use tauri_plugin_android_fs::{AndroidFsExt, FileUri};
        let uri = FileUri::from_uri(zip_path);
        let api = app.android_fs_async();

        let file = api
            .open_file_readable(&uri)
            .await
            .map_err(|e| format!("Failed to open Android content URI '{}': {}", zip_path, e))?;

        let bytes = tauri::async_runtime::spawn_blocking(move || {
            let mut buf = Vec::new();
            std::io::Read::read_to_end(&mut std::io::BufReader::new(file), &mut buf)?;
            Ok::<Vec<u8>, std::io::Error>(buf)
        })
        .await
        .map_err(|e| format!("Read task panicked: {}", e))?
        .map_err(|e| format!("Failed to read content URI '{}': {}", zip_path, e))?;

        Ok(ZipInput::Memory(Cursor::new(bytes)))
    } else {
        let path = PathBuf::from(zip_path);
        if !path.exists() {
            return Err(format!("ZIP file not found: {zip_path}"));
        }
        let file =
            fs::File::open(&path).map_err(|e| format!("Failed to open '{}': {}", zip_path, e))?;
        Ok(ZipInput::File(file))
    }
}

/// Seekable reader that abstracts over a real file (desktop) or an
/// in-memory buffer (Android content:// URI).
pub(crate) enum ZipInput {
    File(fs::File),
    Memory(Cursor<Vec<u8>>),
}

impl Read for ZipInput {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            ZipInput::File(f) => f.read(buf),
            ZipInput::Memory(c) => c.read(buf),
        }
    }
}

impl Seek for ZipInput {
    fn seek(&mut self, pos: io::SeekFrom) -> io::Result<u64> {
        match self {
            ZipInput::File(f) => f.seek(pos),
            ZipInput::Memory(c) => c.seek(pos),
        }
    }
}

/// Extract every entry from a seekable ZIP reader into `dest`, preserving
/// directory structure. Empty directory entries (`/`-suffixed names) are
/// honoured.
fn extract_zip(reader: impl Read + Seek, dest: &Path) -> io::Result<()> {
    fs::create_dir_all(dest)?;
    let mut archive = zip::ZipArchive::new(reader)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;

    for i in 0..archive.len() {
        let mut entry = archive
            .by_index(i)
            .map_err(|e| io::Error::new(io::ErrorKind::Other, e.to_string()))?;
        let entry_name = entry.name().to_string();

        // Skip absolute paths and parent-dir escapes for safety.
        if entry_name.starts_with('/') || entry_name.split('/').any(|c| c == "..") {
            continue;
        }

        let out_path = dest.join(&entry_name);

        if entry.is_dir() {
            fs::create_dir_all(&out_path)?;
            continue;
        }

        if let Some(parent) = out_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut out = fs::File::create(&out_path)?;
        io::copy(&mut entry, &mut out)?;
    }
    Ok(())
}

/// If `dir` contains exactly one subdirectory and no files, return that
/// subdirectory. Otherwise return `dir` itself. This lets users zip either
/// `framework/...` or the bare contents.
pub(crate) fn resolve_package_root(dir: &Path) -> PathBuf {
    let mut entries = match fs::read_dir(dir) {
        Ok(it) => it.flatten(),
        Err(_) => return dir.to_path_buf(),
    };

    let first = match entries.next() {
        Some(e) => e,
        None => return dir.to_path_buf(),
    };
    if entries.next().is_some() {
        return dir.to_path_buf();
    }

    let path = first.path();
    if path.is_dir() {
        path
    } else {
        dir.to_path_buf()
    }
}

// ---------------------------------------------------------------------------
// Tauri commands
// ---------------------------------------------------------------------------

/// Tauri command: stage a framework from a picked ZIP file. Extracts + parses
/// the manifest but performs no writes to the live data dirs. Returns the
/// parsed framework so the UI can show what it will install, or `null` if
/// the user cancelled the file dialog.
#[tauri::command]
pub async fn stage_framework_from_file(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<Option<StagedFramework>, String> {
    use tauri_plugin_dialog::DialogExt;

    // Blocking file picker. On Android this returns a content:// URI which
    // `open_zip` knows how to stream into memory.
    let zip_path = app
        .dialog()
        .file()
        .add_filter("ZIP archive", &["zip"])
        .blocking_pick_file();
    let zip_path = match zip_path {
        Some(p) => p,
        None => return Ok(None), // user cancelled
    };
    let zip_path_str = file_path_to_string(&zip_path);

    let staging_dir = state.staging_dir.clone();
    let tmp_base = state.data_dir.join(".tmp");

    // Read the ZIP via the platform-aware opener, then stage it.
    let zip_input = open_zip(&app, &zip_path_str).await?;

    tauri::async_runtime::spawn_blocking(move || {
        stage_to_persistent(zip_input, &tmp_base, &staging_dir, "")
    })
    .await
    .map_err(|e| format!("Stage task failed: {}", e))?
    .map(Some)
}

/// Tauri command: stage a framework from an update-channel index URL.
/// Fetches the index, downloads + verifies the ZIP (streaming progress to
/// `framework-download-progress`), extracts + parses it into the staging
/// dir. No writes to the live data dirs.
#[tauri::command]
pub async fn stage_framework_from_url(
    url: String,
    state: State<'_, AppState>,
    app: AppHandle,
) -> Result<StagedFramework, String> {
    let staging_dir = state.staging_dir.clone();
    let tmp_base = state.data_dir.join(".tmp");

    tauri::async_runtime::spawn_blocking(move || -> Result<StagedFramework, String> {
        // 1. Fetch + parse the index.
        let index = crate::framework_updater::fetch_index(&url)?;

        // 2. Download + verify the ZIP, streaming progress to the UI.
        let progress_app = app.clone();
        let bytes = crate::framework_updater::download_bytes(&index, &tmp_base, |d, t| {
            let _ = progress_app.emit(
                "framework-download-progress",
                serde_json::json!({ "downloaded": d, "total": t }),
            );
        })?;

        // 3. Extract + parse into the persistent staging dir.
        stage_to_persistent(
            Cursor::new(bytes),
            &tmp_base,
            &staging_dir,
            &url, // source_url for the eventual install record
        )
    })
    .await
    .map_err(|e| format!("Stage task failed: {}", e))?
}

/// Tauri command: re-read the currently staged framework, or `null` if
/// nothing is staged.
#[tauri::command]
pub fn get_staged_framework(state: State<'_, AppState>) -> Option<StagedFramework> {
    let meta = read_staged_meta(&state.staging_dir).ok()?;
    Some(StagedFramework {
        manifest: meta.manifest,
        source_url: meta.source_url,
        has_setup: meta.has_setup,
    })
}

/// Tauri command: install the currently staged framework. Base lands plus
/// the parts the setup script loaded before (an update re-applies the
/// user's selection); the staged package is kept for the setup script and
/// staging is reset. When the result's `setup` is true the caller starts
/// the script (`setup::start_setup_script`).
#[tauri::command]
pub async fn install_staged_framework(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<ImportResult, String> {
    let staging_dir = state.staging_dir.clone();
    let data_dir = state.data_dir.clone();
    let agent_root = state.agent_dir.clone();
    let prompts_root = state.data_dir.join("prompts");

    let result = tauri::async_runtime::spawn_blocking(move || -> Result<ImportResult, String> {
        let meta = read_staged_meta(&staging_dir)?;
        // An update (same id) re-applies what the setup script loaded
        // before; anything else installs base alone.
        let parts = package_manifest::read_installed_framework(&data_dir)
            .filter(|record| record.id == meta.manifest.id)
            .map(|record| record.parts)
            .unwrap_or_default();
        let mut result = install_framework(
            &meta.root,
            &meta.source_url,
            &meta.manifest,
            &parts,
            &data_dir,
            &agent_root,
            &prompts_root,
        )?;
        // The install is committed; keeping the package is what lets the
        // setup script load parts — a failure here is reported, not fatal.
        if let Err(e) = keep_installed_package(&staging_dir, &installed_pkg_dir(&data_dir)) {
            result.note = Some(format!(
                "{e} — the setup script cannot load parts until the framework is reinstalled."
            ));
        }
        Ok(result)
    })
    .await
    .map_err(|e| format!("Install task failed: {}", e))??;
    // The prompt store and `{{include}}` targets (e.g. USER.md) were just
    // rewritten — the frontend rebuilds its cached system prompt so the
    // agent doesn't keep running the previous framework's prompts.
    let _ = app.emit(crate::PROMPT_INPUTS_CHANGED, ());
    Ok(result)
}

/// Tauri command: discard anything currently staged.
#[tauri::command]
pub async fn discard_staged_framework(state: State<'_, AppState>) -> Result<(), String> {
    let staging_dir = state.staging_dir.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let _ = fs::remove_dir_all(&staging_dir);
        fs::create_dir_all(&staging_dir).ok();
        Ok::<(), String>(())
    })
    .await
    .map_err(|e| format!("Discard task failed: {}", e))?
}

// ---------------------------------------------------------------------------
// Persistent staging helpers
// ---------------------------------------------------------------------------

/// Parsed framework read back from the staging dir.
struct StagedMeta {
    root: PathBuf,
    manifest: Manifest,
    source_url: String,
    has_setup: bool,
}

/// Extract `zip_input` into a fresh `staging_dir`, resolve the framework
/// root, parse the manifest + setup script, and persist `source_url`
/// alongside so a later install (possibly in a new app session) still
/// knows where the framework came from. Returns the staged framework
/// descriptor.
fn stage_to_persistent<R: Read + Seek>(
    zip_input: R,
    tmp_base: &Path,
    staging_dir: &Path,
    source_url: &str,
) -> Result<StagedFramework, String> {
    // Extract into a temp dir first (validated), then copy into staging.
    fs::create_dir_all(tmp_base).ok();
    let temp = tempfile::tempdir_in(tmp_base)
        .map_err(|e| format!("Failed to create temp dir: {e}"))?;
    extract_zip(zip_input, temp.path()).map_err(|e| format!("Failed to extract ZIP: {e}"))?;
    let pkg_root = resolve_package_root(temp.path());

    let manifest = Manifest::from_pkg_root(&pkg_root)?;
    let app_version = env!("CARGO_PKG_VERSION");
    if manifest.rejects_app_version(app_version) {
        return Err(format!(
            "This framework requires app version {} or newer (you are running {}). \
             Please update the app before importing.",
            manifest.min_app_version.as_deref().unwrap_or("?"),
            app_version
        ));
    }
    // The pre-script layout (config.json part selection, onboarding.json
    // questionnaire) is refused rather than half-installed: without its
    // config the package would silently come down to base only.
    for legacy in ["config.json", "onboarding.json"] {
        if pkg_root.join(legacy).is_file() {
            return Err(format!(
                "This framework package was built for an older app version — it uses \
                 `{legacy}` for setup. Frameworks now ship an onboarding script \
                 (`base/agent_files/onboarding.js`); update the framework package."
            ));
        }
    }
    let has_setup = crate::setup::validate_package(&pkg_root)?;

    // Reset the persistent staging dir and copy the framework into it.
    let _ = fs::remove_dir_all(staging_dir);
    copy_dir(&pkg_root, staging_dir)
        .map_err(|e| format!("Failed to stage framework: {e}"))?;

    // Persist the source url so install (possibly later) still knows it.
    let _ = fs::write(staging_dir.join(".source_url"), source_url);

    Ok(StagedFramework {
        manifest,
        source_url: source_url.to_string(),
        has_setup,
    })
}

/// Read the staged framework back from disk (used by `get_staged_framework`
/// and `install_staged_framework`).
fn read_staged_meta(staging_dir: &Path) -> Result<StagedMeta, String> {
    if !staging_dir.join("manifest.json").is_file() {
        return Err("No framework is staged.".into());
    }
    let manifest = Manifest::from_pkg_root(staging_dir)?;
    let source_url = fs::read_to_string(staging_dir.join(".source_url")).unwrap_or_default();
    let has_setup = crate::setup::has_setup_script(staging_dir);
    Ok(StagedMeta {
        root: staging_dir.to_path_buf(),
        manifest,
        source_url,
        has_setup,
    })
}

/// Recursively copy a directory tree from `src` to `dest` (overwriting).
fn copy_dir(src: &Path, dest: &Path) -> io::Result<()> {
    if !dest.exists() {
        fs::create_dir_all(dest)?;
    }
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let from = entry.path();
        let to = dest.join(entry.file_name());
        let meta = entry.file_type()?;
        if meta.is_dir() {
            copy_dir(&from, &to)?;
        } else if meta.is_file() {
            fs::copy(&from, &to)?;
        }
    }
    Ok(())
}

/// Normalise a tauri dialog FilePath into a string the opener understands.
pub(crate) fn file_path_to_string(p: &tauri_plugin_dialog::FilePath) -> String {
    match p {
        tauri_plugin_dialog::FilePath::Path(p) => p.to_string_lossy().to_string(),
        tauri_plugin_dialog::FilePath::Url(u) => u.to_string(),
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    const MANIFEST: &str = r#"{ "id": "test-fw", "name": "Test", "description": "d", "version": "1.0.0" }"#;

    /// Write a text file (parents created).
    fn put(root: &Path, rel: &str, text: &str) {
        let p = root.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, text).unwrap();
    }

    /// base/prompts/main_agent.md, base/agent_files/USER.md (preserved
    /// user file), and two intensity parts that both ship
    /// `intensity.md` + a `rules/` tree.
    fn build_framework_root(dir: &Path) {
        put(dir, "manifest.json", MANIFEST);
        put(dir, "base/prompts/main_agent.md", "prompt");
        put(dir, "base/agent_files/intensity.md", "base intensity");
        put(dir, "base/prompts/rules/shared.md", "base shared");
        put(dir, "part_light/agent_files/intensity.md", "light");
        put(dir, "part_light/agent_files/rules/light.md", "light rule");
        put(dir, "part_light/prompts/rules/light.md", "light prompt rule");
        put(dir, "part_hard/agent_files/intensity.md", "hard");
        put(dir, "part_hard/agent_files/rules/hard.md", "hard rule");
        put(dir, "part_hard/prompts/rules/hard.md", "hard prompt rule");
    }

    struct Dirs {
        _data: tempfile::TempDir,
        data: PathBuf,
        prompts: PathBuf,
        agent: PathBuf,
    }

    fn data_dirs() -> Dirs {
        let data = tempdir().unwrap();
        let prompts = data.path().join("prompts");
        let agent = data.path().join("agent_data");
        fs::create_dir_all(&prompts).unwrap();
        fs::create_dir_all(&agent).unwrap();
        Dirs {
            data: data.path().to_path_buf(),
            prompts,
            agent,
            _data: data,
        }
    }

    fn whole(part: &str) -> LoadedPart {
        LoadedPart {
            part: part.into(),
            filter: None,
        }
    }

    fn filtered(part: &str, filter: &str) -> LoadedPart {
        LoadedPart {
            part: part.into(),
            filter: Some(filter.into()),
        }
    }

    fn install(pkg: &Path, parts: &[LoadedPart], d: &Dirs) -> ImportResult {
        let manifest = Manifest::from_pkg_root(pkg).unwrap();
        install_framework(
            pkg,
            "",
            &manifest,
            parts,
            &d.data,
            &d.agent,
            &d.prompts,
        )
        .unwrap()
    }

    #[test]
    fn test_install_base_only() {
        let root = tempdir().unwrap();
        build_framework_root(root.path());
        let d = data_dirs();

        let res = install(root.path(), &[], &d);
        // No parts loaded: base alone (2 prompt files, 1 agent file).
        assert_eq!(res.prompts_files, 2);
        assert_eq!(res.agent_files, 1);
        assert!(!res.setup && !res.updated);
        assert!(d.prompts.join("main_agent.md").is_file());
        assert_eq!(
            fs::read_to_string(d.agent.join("intensity.md")).unwrap(),
            "base intensity"
        );
        assert!(!d.agent.join("rules").exists(), "nothing from a part lands");
        let rec = package_manifest::read_installed_framework(&d.data).unwrap();
        assert!(rec.parts.is_empty());
    }

    #[test]
    fn test_install_lands_setup_script_and_flags_it() {
        let root = tempdir().unwrap();
        build_framework_root(root.path());
        put(
            root.path(),
            "base/agent_files/onboarding.js",
            "/*---\ntitle: Setup\n---*/\nimport { parts } from \"tm:setup\";\n",
        );
        let d = data_dirs();

        let res = install(root.path(), &[], &d);
        assert!(res.setup, "the caller must start the script");
        assert!(d.agent.join("onboarding.js").is_file());

        // An update whose package dropped the script removes the stale
        // one — it would keep running a flow the framework abandoned.
        fs::remove_file(root.path().join("base/agent_files/onboarding.js")).unwrap();
        let res = install(root.path(), &[], &d);
        assert!(res.updated && !res.setup);
        assert!(!d.agent.join("onboarding.js").exists());
    }

    #[test]
    fn test_update_reapplies_loaded_parts() {
        let root = tempdir().unwrap();
        build_framework_root(root.path());
        let d = data_dirs();
        install(root.path(), &[], &d);

        // The record says the setup script loaded the light part (whole)
        // and the hard part narrowed to its prompt rules.
        let mut rec = package_manifest::read_installed_framework(&d.data).unwrap();
        rec.parts = vec![whole("part_light"), filtered("part_hard", "prompts/rules/*.md")];
        package_manifest::write_installed_framework(&d.data, &rec).unwrap();

        let res = install(root.path(), &rec.parts, &d);
        assert!(res.updated);
        assert_eq!(fs::read_to_string(d.agent.join("intensity.md")).unwrap(), "light");
        assert!(d.agent.join("rules/light.md").is_file());
        // Filter honoured: only the hard part's prompt rule, not its agent files.
        assert!(d.prompts.join("rules/hard.md").is_file());
        assert!(!d.agent.join("rules/hard.md").exists());
        let back = package_manifest::read_installed_framework(&d.data).unwrap();
        assert_eq!(back.parts, rec.parts, "the selection survives the update");

        // A part the new package no longer ships is skipped and dropped.
        fs::remove_dir_all(root.path().join("part_light")).unwrap();
        let rec2 = package_manifest::read_installed_framework(&d.data).unwrap();
        install(root.path(), &rec2.parts, &d);
        let back = package_manifest::read_installed_framework(&d.data).unwrap();
        assert_eq!(back.parts, vec![filtered("part_hard", "prompts/rules/*.md")]);
    }

    #[test]
    fn test_merge_part_filter_selects_in_both_folders() {
        let root = tempdir().unwrap();
        build_framework_root(root.path());
        let d = data_dirs();
        let preserve = GlobSet::new(&[]);

        // A path inside the part: matched in the prompt store AND the sandbox.
        let m = merge_part(
            root.path(),
            &filtered("part_light", "rules/*.md"),
            &d.prompts,
            &d.agent,
            &preserve,
        )
        .unwrap();
        assert_eq!(m.prompts + m.agent_files, 2);
        assert!(d.agent.join("rules/light.md").is_file());
        assert!(d.prompts.join("rules/light.md").is_file());
        assert!(!d.agent.join("intensity.md").exists(), "filtered out");
        // A filtered merge creates no empty folders for what it skipped.
        assert!(!d.prompts.join("main_agent.md").exists());

        // The manifest spelling narrows a filter to the prompt store.
        let d2 = data_dirs();
        merge_part(
            root.path(),
            &filtered("part_hard", "prompts/rules/*.md"),
            &d2.prompts,
            &d2.agent,
            &preserve,
        )
        .unwrap();
        assert!(d2.prompts.join("rules/hard.md").is_file());
        assert!(!d2.agent.join("rules").exists());

        // The `agent_files/` spelling narrows the filter to the sandbox.
        let d3 = data_dirs();
        merge_part(
            root.path(),
            &filtered("part_hard", "agent_files/rules/**"),
            &d3.prompts,
            &d3.agent,
            &preserve,
        )
        .unwrap();
        assert!(d3.agent.join("rules/hard.md").is_file());
        assert!(!d3.prompts.join("rules/hard.md").exists());

        // `**` takes everything, like a whole part.
        let d4 = data_dirs();
        let m = merge_part(root.path(), &filtered("part_hard", "**"), &d4.prompts, &d4.agent, &preserve).unwrap();
        assert_eq!(m.prompts + m.agent_files, 3);
        let m = merge_part(root.path(), &whole("part_hard"), &d4.prompts, &d4.agent, &preserve).unwrap();
        assert_eq!(m.prompts + m.agent_files, 3);

        // No empty folders for what a filter skipped.
        put(root.path(), "part_light/prompts/other/x.txt", "x");
        let d5 = data_dirs();
        merge_part(
            root.path(),
            &filtered("part_light", "rules/*.md"),
            &d5.prompts,
            &d5.agent,
            &preserve,
        )
        .unwrap();
        assert!(!d5.prompts.join("other").exists());
        assert!(!d5.agent.join("rules/hard.md").exists());
    }

    #[test]
    fn test_merge_honours_preserve() {
        let root = tempdir().unwrap();
        build_framework_root(root.path());
        let d = data_dirs();
        put(&d.agent, "rules/light.md", "mine");
        let preserve = GlobSet::new(&["rules/**".to_string()]);
        let m = merge_part(
            root.path(),
            &whole("part_light"),
            &d.prompts,
            &d.agent,
            &preserve,
        )
        .unwrap();
        assert_eq!((m.prompts + m.agent_files, m.preserved), (2, 1));
        assert_eq!(fs::read_to_string(d.agent.join("rules/light.md")).unwrap(), "mine");
    }

    /// base + `part_light` + `part_hard` installed in that order (last
    /// load wins): both intensities and rule trees are live, the hard
    /// versions on top.
    fn stacked(pkg: &Path, d: &Dirs) -> Vec<LoadedPart> {
        let loaded = vec![whole("part_light"), whole("part_hard")];
        install(pkg, &loaded, d);
        loaded
    }

    #[test]
    fn test_unmerge_restores_the_provider_below() {
        let root = tempdir().unwrap();
        build_framework_root(root.path());
        let d = data_dirs();
        let loaded = stacked(root.path(), &d);
        assert_eq!(fs::read_to_string(d.agent.join("intensity.md")).unwrap(), "hard");

        // Unload the hard part: its exclusive file goes, and the light
        // intensity is back underneath.
        let out = unmerge_part(
            root.path(),
            &[whole("part_hard")],
            &loaded[..1],
            &d.prompts,
            &d.agent,
            &GlobSet::new(&[]),
        )
        .unwrap();
        assert_eq!((out.prompts, out.agent_files), (1, 1));
        assert_eq!(fs::read_to_string(d.agent.join("intensity.md")).unwrap(), "light");
        assert!(!d.agent.join("rules/hard.md").exists());

        // Unload light too: base is the last provider standing.
        let out = unmerge_part(
            root.path(),
            &[whole("part_light")],
            &[],
            &d.prompts,
            &d.agent,
            &GlobSet::new(&[]),
        )
        .unwrap();
        assert_eq!((out.prompts, out.agent_files), (1, 1));
        assert_eq!(
            fs::read_to_string(d.agent.join("intensity.md")).unwrap(),
            "base intensity"
        );
        assert!(!d.agent.join("rules").join("light.md").exists());
        assert!(d.prompts.join("rules/shared.md").is_file(), "base files stay");
    }

    #[test]
    fn test_unmerge_with_filters_and_preserve() {
        let root = tempdir().unwrap();
        build_framework_root(root.path());
        let d = data_dirs();
        // The user edited a rule the framework also ships, and the
        // manifest protects it.
        let loaded = vec![filtered("part_hard", "rules/*.md")];
        install(root.path(), &loaded, &d);
        put(&d.agent, "rules/hard.md", "my edits");
        let preserve = GlobSet::new(&["rules/hard.md".to_string()]);

        // Unloading the filtered entry removes exactly what it provided,
        // except the preserved file.
        let out = unmerge_part(
            root.path(),
            &loaded,
            &[],
            &d.prompts,
            &d.agent,
            &preserve,
        )
        .unwrap();
        assert_eq!((out.prompts, out.agent_files), (1, 0));
        assert_eq!(fs::read_to_string(d.agent.join("rules/hard.md")).unwrap(), "my edits");
        assert!(!d.prompts.join("rules/hard.md").exists());

        // A filter that no longer matches anything takes nothing away.
        put(root.path(), "part_hard/agent_files/other.md", "x");
        let out = unmerge_part(
            root.path(),
            &[filtered("part_hard", "nope/**")],
            &[],
            &d.prompts,
            &d.agent,
            &preserve,
        )
        .unwrap();
        assert_eq!((out.prompts, out.agent_files), (0, 0));
        assert!(d.prompts.join("main_agent.md").is_file());
    }

    #[test]
    fn test_part_names_and_filters() {
        for good in ["rules", "my-part", "a.b"] {
            assert!(is_part_name(good), "{good}");
        }
        for bad in ["", " ", "base", ".", "..", "a/b", "a\\b", ".git", " rules"] {
            assert!(!is_part_name(bad), "{bad:?}");
        }
        assert!(compile_filter(None).unwrap().is_none());
        assert!(compile_filter(Some("  ")).unwrap().is_none());
        let f = compile_filter(Some("./agent_files/rules/*.md")).unwrap();
        assert!(filter_keeps(f.as_ref(), false, "rules/a.md"));
        assert!(!filter_keeps(f.as_ref(), false, "rules/sub/a.md"));
        assert!(compile_filter(Some("")).unwrap().is_none());
        assert_eq!(
            normalize_filter(Some(" ./agent_files/rules/*.md ")),
            Some("agent_files/rules/*.md".to_string())
        );
        assert_eq!(normalize_filter(Some("prompts/*.md")), Some("prompts/*.md".to_string()));
        // The sandbox spelling stays in the sandbox; the prompt spelling
        // stays in the prompt store; a bare path names both.
        assert!(!filter_keeps(f.as_ref(), true, "rules/a.md"));
        let p = compile_filter(Some("prompts/*.md")).unwrap();
        assert!(filter_keeps(p.as_ref(), true, "a.md"));
        assert!(!filter_keeps(p.as_ref(), false, "a.md"));
        let bare = compile_filter(Some("rules/*.md")).unwrap();
        assert!(filter_keeps(bare.as_ref(), true, "rules/a.md") && filter_keeps(bare.as_ref(), false, "rules/a.md"));
        let all = compile_filter(Some("**")).unwrap();
        assert!(filter_keeps(all.as_ref(), true, "deep/a.md") && filter_keeps(all.as_ref(), false, "b.txt"));

        let root = tempdir().unwrap();
        build_framework_root(root.path());
        put(root.path(), "docs/readme.txt", "not a part");
        put(root.path(), ".hidden/agent_files/x.md", "hidden");
        put(root.path(), "empty_part/README.md", "no payload folders");
        assert_eq!(list_parts(root.path()), vec!["part_hard", "part_light"]);
        assert!(list_parts(&root.path().join("missing")).is_empty());
    }

    #[test]
    fn test_install_rejects_missing_base() {
        let root = tempdir().unwrap();
        put(root.path(), "manifest.json", MANIFEST);
        let d = data_dirs();
        let manifest = Manifest::from_pkg_root(root.path()).unwrap();
        let err = install_framework(
            root.path(),
            "",
            &manifest,
            &[],
            &d.data,
            &d.agent,
            &d.prompts,
        )
        .unwrap_err();
        assert!(err.contains("base/"), "{err}");
    }

    #[test]
    fn test_pruning_follows_the_filters() {
        let root = tempdir().unwrap();
        build_framework_root(root.path());
        put(
            root.path(),
            "manifest.json",
            r#"{ "id": "test-fw", "name": "Test", "description": "d", "version": "1.0.0",
                 "owned_files": ["rules/**", "prompts/rules/**"] }"#,
        );
        let d = data_dirs();
        // v1 of the package shipped an extra rule; it is installed.
        put(root.path(), "part_hard/agent_files/rules/extra.md", "extra");
        install(root.path(), &[whole("part_hard")], &d);
        assert!(d.agent.join("rules/extra.md").is_file());

        // v2 drops the file; the owned, now-absent rule is pruned on update.
        fs::remove_file(root.path().join("part_hard/agent_files/rules/extra.md")).unwrap();
        let rec = package_manifest::read_installed_framework(&d.data).unwrap();
        let res = install(root.path(), &rec.parts, &d);
        assert_eq!(res.pruned, 1, "{} {:?}", res.pruned, res);
        assert!(!d.agent.join("rules/extra.md").exists());
    }

    /// A narrower filter makes the files it drops count as absent: on the
    /// next update, an owned one is pruned and a base file is restored.
    #[test]
    fn test_pruning_when_the_filter_narrows() {
        let root = tempdir().unwrap();
        build_framework_root(root.path());
        put(
            root.path(),
            "manifest.json",
            r#"{ "id": "test-fw", "name": "Test", "description": "d", "version": "1.0.0",
                 "owned_files": ["*.md", "rules/*.md"] }"#,
        );
        put(root.path(), "part_hard/agent_files/extra.md", "extra");
        let d = data_dirs();
        install(root.path(), &[whole("part_hard")], &d);
        assert!(d.agent.join("extra.md").is_file());

        // The same package with the part narrowed to its rules.
        let res = install(root.path(), &[filtered("part_hard", "rules/*.md")], &d);
        assert_eq!(res.pruned, 1, "{res:?}");
        assert!(!d.agent.join("extra.md").exists());
        // `intensity.md` is still shipped — by base: restored, not pruned.
        assert_eq!(
            fs::read_to_string(d.agent.join("intensity.md")).unwrap(),
            "base intensity"
        );
        assert!(d.agent.join("rules/hard.md").is_file());
    }

    /// Build an in-memory ZIP with the given entries.
    fn zip_of(entries: &[(&str, &str)]) -> Cursor<Vec<u8>> {
        use std::io::Write;
        let mut w = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        for (name, text) in entries {
            w.start_file(*name, options).unwrap();
            w.write_all(text.as_bytes()).unwrap();
        }
        w.finish().unwrap()
    }

    #[test]
    fn test_stage_parses_and_keeps_the_package() {
        let tmp = tempdir().unwrap();
        let staging = tmp.path().join("staging");
        fs::create_dir_all(&staging).unwrap();
        let zip = zip_of(&[
            ("manifest.json", MANIFEST),
            ("base/prompts/main_agent.md", "prompt"),
            ("base/agent_files/onboarding.js", "/*---\ntitle: Setup\n---*/\n"),
            ("rules/prompts/a.md", "a"),
        ]);
        let staged = stage_to_persistent(zip, tmp.path(), &staging, "https://example.com/i.json")
            .unwrap();
        assert_eq!(staged.manifest.id, "test-fw");
        assert!(staged.has_setup);
        assert_eq!(staged.source_url, "https://example.com/i.json");
        assert!(staging.join("base/prompts/main_agent.md").is_file());
        assert_eq!(
            fs::read_to_string(staging.join(".source_url")).unwrap(),
            "https://example.com/i.json"
        );

        // A single wrapping folder is peeled off.
        let zip = zip_of(&[("wrapped/manifest.json", MANIFEST), ("wrapped/base/prompts/a.md", "a")]);
        let staged = stage_to_persistent(zip, tmp.path(), &staging, "").unwrap();
        assert!(!staged.has_setup);
        assert!(staging.join("base/prompts/a.md").is_file());

        // Installing moves the staged tree to the kept-package slot and
        // empties staging.
        let data = tmp.path().join("data");
        let agent = data.join("agent_data");
        let prompts = data.join("prompts");
        fs::create_dir_all(&agent).unwrap();
        fs::create_dir_all(&prompts).unwrap();
        let manifest = Manifest::from_pkg_root(&staging).unwrap();
        install_framework(&staging, "", &manifest, &[], &data, &agent, &prompts).unwrap();
        keep_installed_package(&staging, &installed_pkg_dir(&data)).unwrap();
        let pkg = installed_pkg_dir(&data);
        assert!(pkg.join("base/prompts/a.md").is_file(), "the package is kept for setup");
        assert!(!staging.join("manifest.json").exists(), "staging is reset");
        assert!(staging.is_dir());
    }

    #[test]
    fn test_stage_refuses_the_pre_script_layout() {
        let tmp = tempdir().unwrap();
        let staging = tmp.path().join("staging");
        fs::create_dir_all(&staging).unwrap();
        for legacy in ["config.json", "onboarding.json"] {
            let zip = zip_of(&[("manifest.json", MANIFEST), (legacy, "{}")]);
            let err = stage_to_persistent(zip, tmp.path(), &staging, "").unwrap_err();
            assert!(err.contains(legacy), "{err}");
            assert!(err.contains("onboarding script"), "{err}");
        }
    }

    #[test]
    fn test_stage_rejects_an_invalid_setup_script() {
        let tmp = tempdir().unwrap();
        let staging = tmp.path().join("staging");
        fs::create_dir_all(&staging).unwrap();
        // A script wearing the routine grammar (a `schedule:` key).
        let zip = zip_of(&[
            ("manifest.json", MANIFEST),
            (
                "base/agent_files/onboarding.js",
                "/*---\ntitle: Setup\nschedule: daily\n---*/\n",
            ),
        ]);
        let err = stage_to_persistent(zip, tmp.path(), &staging, "").unwrap_err();
        assert!(err.contains("schedule"), "{err}");
    }
}
