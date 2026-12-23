// Builds the macOS File Provider extension and its host helper (Swift, in macos/fileprovider)
// when compiling for macOS with `swiftc` available (Xcode or the Command Line Tools). The
// binaries are embedded in `sdrive` and written into sdrive.app by `sdrive app install`.
// Elsewhere, or without swiftc, on-demand files are simply not available (cfg `fp_built` unset).
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rustc-check-cfg=cfg(fp_built)");
    // Build id shown by the app and `sdrive --version`: git commit (+ "-dirty").
    println!("cargo:rerun-if-changed=.git/HEAD");
    println!("cargo:rerun-if-changed=.git/index");
    let git = |args: &[&str]| {
        Command::new("git")
            .args(args)
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
    };
    let mut build = git(&["rev-parse", "--short", "HEAD"]).unwrap_or_else(|| "unknown".into());
    if git(&["status", "--porcelain", "--untracked-files=no"]).is_some_and(|s| !s.is_empty()) {
        build.push_str("-dirty");
    }
    println!("cargo:rustc-env=SDRIVE_BUILD={build}");
    // Windows gives the main thread 1 MB of stack, too little for `sdrive`; macOS and Linux: 8 MB.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let arg = match std::env::var("CARGO_CFG_TARGET_ENV").as_deref() {
            Ok("msvc") => "/STACK:8388608",
            _ => "-Wl,--stack,8388608",
        };
        println!("cargo:rustc-link-arg-bins={arg}");
    }
    println!("cargo:rerun-if-changed=macos/fileprovider/Extension.swift");
    println!("cargo:rerun-if-changed=macos/fileprovider/Host.swift");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos") || std::env::var_os("SDRIVE_NO_SWIFT").is_some() {
        return;
    }
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let target = match std::env::var("CARGO_CFG_TARGET_ARCH").as_deref() {
        Ok("aarch64") => "arm64-apple-macos15.0",
        _ => "x86_64-apple-macos15.0",
    };
    let swiftc = |args: &[&str]| -> bool {
        Command::new("xcrun")
            .arg("swiftc")
            .args(["-O", "-target", target])
            .args(args)
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    };
    let ext = out.join("sdrive-fp");
    let host = out.join("sdrive-fp-host");
    let ok = swiftc(&[
        "-module-name",
        "SdriveFP",
        "-parse-as-library",
        "-application-extension",
        "macos/fileprovider/Extension.swift",
        "-framework",
        "FileProvider",
        "-Xlinker",
        "-e",
        "-Xlinker",
        "_NSExtensionMain",
        "-o",
        ext.to_str().unwrap(),
    ]) && swiftc(&[
        "macos/fileprovider/Host.swift",
        "-framework",
        "FileProvider",
        "-o",
        host.to_str().unwrap(),
    ]);
    if ok {
        println!("cargo:rustc-cfg=fp_built");
    } else {
        println!("cargo:warning=swiftc not available: building without on-demand files (File Provider)");
    }
}
