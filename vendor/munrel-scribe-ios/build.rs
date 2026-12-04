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
        "PYTHON",
        "CMAKE",
        "CC",
        "CXX",
    ] {
        println!("cargo:rerun-if-env-changed={name}");
    }
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("ios") {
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
    let cmake = env::var("CMAKE").unwrap_or_else(|_| "cmake".into());
    let profile = if env::var("OPT_LEVEL").as_deref() == Ok("0") {
        "Debug"
    } else {
        "Release"
    };
    let mut configure = Command::new(&cmake);
    configure
        .arg("-S")
        .arg(root.join("native"))
        .arg("-B")
        .arg(&build)
        .arg("-DCMAKE_SYSTEM_NAME=iOS")
        .arg("-DCMAKE_TRY_COMPILE_TARGET_TYPE=STATIC_LIBRARY")
        .arg(format!("-DCMAKE_OSX_SYSROOT={sdk}"))
        .arg(format!("-DCMAKE_OSX_ARCHITECTURES={arch}"))
        .arg(format!("-DCMAKE_BUILD_TYPE={profile}"))
        .arg(format!("-DSCRIBE_ISOLATED_SOURCE={}", source.display()))
        .arg("-DCMAKE_XCODE_ATTRIBUTE_CODE_SIGNING_ALLOWED=NO");
    if let Ok(version) = env::var("IPHONEOS_DEPLOYMENT_TARGET") {
        configure.arg(format!("-DCMAKE_OSX_DEPLOYMENT_TARGET={version}"));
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
    // Symbol visibility does not isolate static libraries. Refuse the archive
    // unless its actual Mach-O definitions/references pass the namespace audit.
    run(Command::new(&python)
        .arg(root.join("tools/audit_symbols.py"))
        .arg(&archive));
    println!("cargo:rustc-link-search=native={}", build.display());
    println!("cargo:rustc-link-lib=static=munrel_scribe_ios_native");
    println!("cargo:rustc-link-lib=c++");
}
