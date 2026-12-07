// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//
// Two jobs:
//
// 1. Compile ui/app.slint into Rust (the `slint::include_modules!()` call in
//    src/lib.rs consumes the generated file).
// 2. Make the shared transcribe.cpp runtime findable. On macOS the engine is
//    built with the `shared` feature, so the binary needs `libtranscribe`
//    (and the ONNX Runtime, for the Silero gate) as nested code. The library
//    cannot inject an rpath into *its* dependents, so the app does it here and
//    copies the build's runtime libraries to a stable `target/<profile>/
//    transcribe-libs/` folder the packaging scripts and `cargo run` both read.

use std::path::PathBuf;
use std::{env, fs};

fn main() {
    println!("cargo:rerun-if-env-changed=DEP_TRANSCRIBE_CPP_RUNTIME_DIR");
    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();

    // (2) Shared runtime libraries.
    if let Some(runtime_dir) = env::var_os("DEP_TRANSCRIBE_CPP_RUNTIME_DIR") {
        let runtime_dir = PathBuf::from(runtime_dir);
        if let Some(profile_dir) = profile_dir() {
            let destination = profile_dir.join("transcribe-libs");
            if fs::create_dir_all(&destination).is_ok() {
                let mut copied = 0;
                if let Ok(entries) = fs::read_dir(&runtime_dir) {
                    for entry in entries.flatten() {
                        let path = entry.path();
                        let name = path
                            .file_name()
                            .and_then(|name| name.to_str())
                            .unwrap_or_default();
                        let is_library = name.ends_with(".dylib")
                            || name.ends_with(".dll")
                            || name.ends_with(".so")
                            || name.contains(".so.");
                        if is_library && copy_fresh(&path, &destination.join(name)).is_ok() {
                            copied += 1;
                        }
                    }
                }
                if copied == 0 {
                    // Better a loud build than an installer missing its runtime.
                    println!(
                        "cargo:warning=no transcribe runtime library found in {}",
                        runtime_dir.display()
                    );
                }
            }
        }
    } else if target_os == "macos" {
        // Cargo.toml depends on `transcribe-cpp` directly for this variable;
        // without it the bundle would ship without `libtranscribe`.
        println!(
            "cargo:warning=DEP_TRANSCRIBE_CPP_RUNTIME_DIR is not set: no transcribe runtime library to bundle"
        );
    }

    // (3) Scribe's `llama-server` for `cargo run`. A packaged app carries it in
    // Contents/Resources/scribe-runtime (package-macos.sh), but a development
    // build has no bundle: without this copy `munrel_live::scribe::find_server`
    // finds nothing and « Nettoyage Scribe » stays greyed out. The folder lands
    // in target/<profile>/scribe-runtime/, the first place find_server looks.
    stage_scribe_runtime(&target_os);

    if target_os == "macos" {
        // Bundled app: Contents/Frameworks. `cargo run`: target/<profile>/.
        println!("cargo:rustc-link-arg=-Wl,-rpath,@executable_path/../Frameworks");
        println!("cargo:rustc-link-arg=-Wl,-rpath,@executable_path/transcribe-libs");
    }
    if target_os == "linux" {
        println!("cargo:rustc-link-arg=-Wl,-rpath,$ORIGIN/transcribe-libs");
    }

    // (4) Windows: the app icon in the .exe (resource 1), for Explorer and
    // for the windows themselves: munrel_first_run::chrome reads it back for
    // the title bar and the taskbar (without it, Windows' blank icon).
    if target_os == "windows" {
        embed_icon(
            &PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"))
                .join("packaging/windows/installer.ico"),
        );
    }

    // (1) The UI. Every control is ours (ui/components, ui/theme): no std-widgets
    // style to select. The sign-in and onboarding windows are the Munrel apps'
    // shared ones (munrel-first-run): their Slint sources come through the
    // `@munrel-first-run` library path, their translations are merged into the
    // bundle (the app has no catalogs of its own yet: French source, plus the
    // languages of those windows).
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let first_run = munrel_first_run::ui_dir()
        .canonicalize()
        .expect("munrel-first-run ui");
    let lang = munrel_first_run::build::merge_catalogs(
        &PathBuf::from("lang"),
        &out_dir,
        &env::var("CARGO_PKG_NAME").expect("CARGO_PKG_NAME"),
    )
    .expect("merge the translation catalogs");
    let config = slint_build::CompilerConfiguration::new()
        .with_library_paths(
            [(munrel_first_run::LIBRARY.to_string(), first_run)]
                .into_iter()
                .collect(),
        )
        .with_bundled_translations(lang)
        .with_default_translation_context(slint_build::DefaultTranslationContext::None);
    let entry = if target_os == "ios" || target_os == "android" {
        "ui/mobile.slint"
    } else {
        "ui/app.slint"
    };
    slint_build::compile_with_config(entry, config).expect("compile the Munrel Dictate UI");
    println!("cargo:rerun-if-changed=ui");
}

/// Copy a `llama-server` runtime folder beside the development executable.
/// Sources, first one holding the binary wins: `MUNREL_DICTATE_SCRIBE_RUNTIME`
/// (a folder), the stage of `scripts/fetch-scribe-runtime.sh`
/// (`build/scribe-runtime-<platform>`). A checkout that keeps a runtime
/// elsewhere points the variable at it (its `.cargo/config.toml` `[env]`).
/// None found: a warning, and the app runs without Scribe.
fn stage_scribe_runtime(target_os: &str) {
    println!("cargo:rerun-if-env-changed=MUNREL_DICTATE_SCRIBE_RUNTIME");
    let binary = if target_os == "windows" {
        "llama-server.exe"
    } else {
        "llama-server"
    };
    let platform = match (
        target_os,
        env::var("CARGO_CFG_TARGET_ARCH")
            .unwrap_or_default()
            .as_str(),
    ) {
        ("macos", "aarch64") => "macos-arm64",
        ("macos", _) => "macos-x64",
        ("windows", _) => "windows-x64",
        _ => return, // No Scribe runtime is published for this platform.
    };
    let manifest = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let mut sources: Vec<PathBuf> = env::var_os("MUNREL_DICTATE_SCRIBE_RUNTIME")
        .map(PathBuf::from)
        .into_iter()
        .collect();
    sources.push(
        manifest
            .join("build")
            .join(format!("scribe-runtime-{platform}")),
    );
    for source in &sources {
        println!("cargo:rerun-if-changed={}", source.join(binary).display());
    }
    let Some(source) = sources.into_iter().find(|dir| dir.join(binary).is_file()) else {
        println!(
            "cargo:warning=no Scribe runtime ({binary}) to stage: « Nettoyage Scribe » will be unavailable in this build"
        );
        return;
    };
    let Some(profile_dir) = profile_dir() else {
        return;
    };
    let destination = profile_dir.join("scribe-runtime");
    if fs::create_dir_all(&destination).is_err() {
        return;
    }
    let Ok(entries) = fs::read_dir(&source) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_file()
            && let Err(error) = copy_fresh(&path, &destination.join(entry.file_name()))
        {
            println!(
                "cargo:warning=Scribe runtime: {} not copied ({error})",
                path.display()
            );
        }
    }
}

/// target/<profile>/, where the executable lands. OUT_DIR sits under its
/// `build/` folder, one or two levels deep depending on Cargo's layout
/// (`build/<pkg>-<hash>/out` or `build/<pkg>/<hash>/out`): the parent of the
/// nearest `build` ancestor, never a fixed number of `pop()`.
fn profile_dir() -> Option<PathBuf> {
    let out_dir = PathBuf::from(env::var_os("OUT_DIR")?);
    out_dir
        .ancestors()
        .find(|dir| dir.file_name().is_some_and(|name| name == "build"))
        .and_then(|build| build.parent())
        .map(PathBuf::from)
}

/// Copy `from` to `to` without ever rewriting a signed binary in place: macOS
/// caches a file's code signature per inode, so overwriting the same file
/// makes the kernel kill the next process that loads it (SIGKILL, « Code
/// Signature Invalid »). An identical file is left alone; otherwise the old
/// one is removed first and the copy is a new file. `fs::copy` keeps the
/// permission bits (llama-server stays executable).
/// Compiles a one-line resource script (`1 ICON "<ico>"`) into the binary.
fn embed_icon(ico: &std::path::Path) {
    println!("cargo:rerun-if-changed={}", ico.display());
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let rc = out_dir.join("app-icon.rc");
    let path = ico.display().to_string().replace('\\', "\\\\");
    fs::write(&rc, format!("1 ICON \"{path}\"\n")).expect("app-icon.rc");
    if let Err(error) = embed_resource::compile(&rc, embed_resource::NONE).manifest_optional() {
        println!("cargo:warning=app icon not embedded: {error}");
    }
}

fn copy_fresh(from: &std::path::Path, to: &std::path::Path) -> std::io::Result<()> {
    if fs::read(to)
        .ok()
        .is_some_and(|old| fs::read(from).is_ok_and(|new| new == old))
    {
        return Ok(());
    }
    let _ = fs::remove_file(to);
    fs::copy(from, to).map(|_| ())
}
