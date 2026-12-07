use std::{env, path::PathBuf, process::Command};

fn run(command: &mut Command) {
    let status = command
        .status()
        .expect("Unable to launch the embedded Scribe build tool");
    assert!(status.success(), "Embedded Scribe tool failed: {command:?}");
}

fn main() {
    for source in ["vendor", "UPSTREAM.json", "native", "tools"] {
        println!("cargo:rerun-if-changed={source}");
    }
    for name in [
        "SDKROOT",
        "IPHONEOS_DEPLOYMENT_TARGET",
        "ANDROID_NDK_HOME",
        "ANDROID_NDK_ROOT",
        "CMAKE_TOOLCHAIN_FILE",
        "ANDROID_ABI",
        "ANDROID_PLATFORM",
        "PYTHON",
        "CMAKE",
        "CC",
        "CXX",
    ] {
        println!("cargo:rerun-if-env-changed={name}");
    }
    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os != "ios" && target_os != "android" {
        return;
    }
    let root = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let source = out.join("isolated-source");
    let build = out.join("native-build");
    let python = env::var("PYTHON").unwrap_or_else(|_| "python3".into());
    run(Command::new(&python)
        .arg(root.join("tools/prepare_sources.py"))
        .arg("--output")
        .arg(&source));
    let target = env::var("TARGET").unwrap();
    let cmake = env::var("CMAKE").unwrap_or_else(|_| "cmake".into());
    // Always optimize the native ggml/llama.cpp library: -O0 CPU inference is
    // 20-50x slower and makes on-device Scribe appear hung in debug builds.
    let profile = "Release";

    let mut configure = Command::new(&cmake);
    configure
        .arg("-S")
        .arg(root.join("native"))
        .arg("-B")
        .arg(&build)
        .arg(format!("-DCMAKE_BUILD_TYPE={profile}"))
        .arg(format!("-DSCRIBE_ISOLATED_SOURCE={}", source.display()));

    if target_os == "ios" {
        let simulator = target.contains("sim") || target.starts_with("x86_64");
        let arch = if target.starts_with("aarch64") {
            "arm64"
        } else if target.starts_with("x86_64") {
            "x86_64"
        } else {
            panic!("Unsupported iOS architecture: {target}");
        };
        let sdk = env::var("SDKROOT").unwrap_or_else(|_| {
            let output = Command::new("xcrun")
                .args([
                    "--sdk",
                    if simulator {
                        "iphonesimulator"
                    } else {
                        "iphoneos"
                    },
                    "--show-sdk-path",
                ])
                .output()
                .expect("iOS SDK lookup failed");
            assert!(output.status.success(), "iOS SDK is unavailable");
            String::from_utf8(output.stdout)
                .expect("Invalid iOS SDK path")
                .trim()
                .to_owned()
        });
        configure
            .arg("-DCMAKE_SYSTEM_NAME=iOS")
            .arg("-DCMAKE_TRY_COMPILE_TARGET_TYPE=STATIC_LIBRARY")
            .arg(format!("-DCMAKE_OSX_SYSROOT={sdk}"))
            .arg(format!("-DCMAKE_OSX_ARCHITECTURES={arch}"))
            .arg("-DCMAKE_XCODE_ATTRIBUTE_CODE_SIGNING_ALLOWED=NO");
        if let Ok(version) = env::var("IPHONEOS_DEPLOYMENT_TARGET") {
            configure.arg(format!("-DCMAKE_OSX_DEPLOYMENT_TARGET={version}"));
        }
    } else {
        let abi = env::var("ANDROID_ABI").unwrap_or_else(|_| {
            if target.starts_with("aarch64") {
                "arm64-v8a".into()
            } else if target.starts_with("x86_64") {
                "x86_64".into()
            } else if target.starts_with("armv7") || target.starts_with("arm") {
                "armeabi-v7a".into()
            } else if target.starts_with("i686") {
                "x86".into()
            } else {
                panic!("Unsupported Android architecture: {target}");
            }
        });
        let platform = env::var("ANDROID_PLATFORM").unwrap_or_else(|_| "android-28".into());
        let toolchain_file = env::var("CMAKE_TOOLCHAIN_FILE").unwrap_or_else(|_| {
            let ndk = env::var("ANDROID_NDK_HOME")
                .or_else(|_| env::var("ANDROID_NDK_ROOT"))
                .expect("CMAKE_TOOLCHAIN_FILE or ANDROID_NDK_HOME must be set for Android builds");
            PathBuf::from(ndk)
                .join("build/cmake/android.toolchain.cmake")
                .to_string_lossy()
                .into_owned()
        });
        configure
            .arg(format!("-DCMAKE_TOOLCHAIN_FILE={toolchain_file}"))
            .arg(format!("-DANDROID_ABI={abi}"))
            .arg(format!("-DANDROID_PLATFORM={platform}"))
            .arg("-DANDROID_STL=c++_shared");
    }

    run(&mut configure);
    // Limit native compilation to two parallel jobs.
    run(Command::new(&cmake)
        .arg("--build")
        .arg(&build)
        .arg("--config")
        .arg(profile)
        .args(["--parallel", "2"]));
    let archive = build.join("libmunrel_scribe_ios_native.a");
    if target_os == "ios" {
        // Symbol visibility does not isolate static libraries. Refuse the archive
        // unless its actual Mach-O definitions/references pass the namespace audit.
        run(Command::new(&python)
            .arg(root.join("tools/audit_symbols.py"))
            .arg(&archive));
    }
    println!("cargo:rustc-link-search=native={}", build.display());
    println!("cargo:rustc-link-lib=static=munrel_scribe_ios_native");
    if target_os == "ios" {
        println!("cargo:rustc-link-lib=c++");
    } else {
        println!("cargo:rustc-link-lib=c++_shared");
    }
}
