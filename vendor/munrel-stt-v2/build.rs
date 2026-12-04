// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
use std::{env, fs, path::PathBuf};

fn main() {
    println!("cargo:rerun-if-env-changed=VULKAN_SDK");

    if env::var_os("CARGO_CFG_TARGET_OS").as_deref() == Some("windows".as_ref())
        && env::var_os("CARGO_FEATURE_TRANSCRIBE_CPP_VULKAN").is_some()
    {
        expose_windows_vulkan_import_library();
    }
}

fn expose_windows_vulkan_import_library() {
    let sdk = PathBuf::from(
        env::var_os("VULKAN_SDK")
            .expect("transcribe-cpp-vulkan requires VULKAN_SDK to point at the Khronos Vulkan SDK"),
    );
    let source = sdk.join("Lib").join("vulkan-1.lib");
    assert!(
        source.is_file(),
        "Vulkan import library is missing: {}",
        source.display()
    );

    // transcribe-cpp-sys 0.2.2's generated Windows link manifest asks rustc
    // for `vulkan.lib`, while the Khronos SDK publishes `vulkan-1.lib` (and
    // the import archive itself correctly targets vulkan-1.dll). Expose the
    // same archive under the requested linker name in this crate's OUT_DIR.
    let output = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR is defined"));
    let alias = output.join("vulkan.lib");
    fs::copy(&source, &alias).unwrap_or_else(|error| {
        panic!(
            "failed to expose {} as {}: {error}",
            source.display(),
            alias.display()
        )
    });
    println!("cargo:rustc-link-search=native={}", output.display());

    // Static transcribe.cpp links ggml-vulkan into the final binary, which then
    // needs the real `vulkan-1.lib` import library too. (With `shared`, Vulkan
    // was resolved inside ggml-vulkan.dll and the exe never asked for it.)
    println!(
        "cargo:rustc-link-search=native={}",
        sdk.join("Lib").display()
    );
}
