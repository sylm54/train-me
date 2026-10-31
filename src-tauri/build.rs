fn main() {
    // Embed the pocket-tts model configs (one YAML per checkpoint) so the
    // binary carries the whole checkpoint catalog without shipping data files.
    let manifest_dir = std::path::PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let configs_dir = manifest_dir.join("pocket_tts").join("configs");
    println!("cargo:rerun-if-changed={}", configs_dir.display());
    let mut configs: Vec<(String, std::path::PathBuf)> = std::fs::read_dir(&configs_dir)
        .unwrap_or_else(|e| panic!("cannot list {}: {e}", configs_dir.display()))
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "yaml"))
        .map(|path| {
            (
                path.file_stem().unwrap().to_string_lossy().into_owned(),
                path,
            )
        })
        .collect();
    configs.sort();
    use std::fmt::Write as _;
    let mut out = String::from(
        "/// The pocket-tts model configs, by checkpoint id.\npub const CONFIGS: &[(&str, &str)] = &[\n",
    );
    for (name, path) in &configs {
        println!("cargo:rerun-if-changed={}", path.display());
        writeln!(out, "    ({name:?}, include_str!({:?})),", path).unwrap();
    }
    out.push_str("];\n");
    let out_path =
        std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("pocket_tts_configs.rs");
    std::fs::write(out_path, out).unwrap();

    // The app's embedded manifest (tauri_build) declares the Common-
    // Controls v6 side-by-side dependency; TEST binaries get no manifest
    // of their own. Anything that retains tao/muda dialog code (the js
    // runtime tests root the js module, which roots the Tauri command
    // machinery) then imports `TaskDialogIndirect` — which only exists
    // in comctl32 v6 — and the whole test exe dies at load with
    // STATUS_ENTRYPOINT_NOT_FOUND (the same Windows import-table failure
    // mode schedule.rs documents for the notification plugin). Declaring
    // the dependency on the linker line gives every linked target (the
    // app included — identical declaration to a stock Win32 app) a
    // manifest entry that resolves comctl32 v6. The flag is MSVC-only,
    // so gate it on the target (CARGO_CFG_TARGET_OS, not the host):
    // emitting it for Android puts it on the NDK clang link line, which
    // rejects it as a missing file.
    if std::env::var("CARGO_CFG_TARGET_OS").is_ok_and(|os| os == "windows") {
        println!(
            "cargo:rustc-link-arg=/MANIFESTDEPENDENCY:type='win32' \
             name='Microsoft.Windows.Common-Controls' version='6.0.0.0' \
             publicKeyToken='6595b64144ccf1df' language='*' \
             processorArchitecture='*'"
        );
    }

    tauri_build::build()
}
