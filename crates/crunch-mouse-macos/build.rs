use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=src/sck_bridge.m");
    if env::var_os("CARGO_FEATURE_SCREEN_CAPTURE_KIT").is_none()
        || env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos")
    {
        return;
    }

    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let object = out.join("sck_bridge.o");
    // Keep @available checks intact even when clang defaults to the build host OS.
    let (arch, minimum) = match env::var("CARGO_CFG_TARGET_ARCH").as_deref() {
        Ok("aarch64") => ("arm64", "-mmacosx-version-min=11.0"),
        Ok("x86_64") => ("x86_64", "-mmacosx-version-min=10.12"),
        _ => panic!("Unsupported macOS architecture / 未対応のmacOS CPUです"),
    };
    // No downloaded dependencies. Only opt-in macOS builds need the platform SDK.
    let compile = Command::new("xcrun")
        .args([
            "--sdk",
            "macosx",
            "clang",
            "-arch",
            arch,
            minimum,
            "-fobjc-arc",
            "-fblocks",
            "-fno-modules",
            "-O2",
            "-Wall",
            "-Wextra",
            "-c",
            "src/sck_bridge.m",
            "-o",
        ])
        .arg(&object)
        .status();
    assert!(
        compile.is_ok_and(|s| s.success()),
        "Cannot build the optional capture bridge / 連続取得機能をビルドできませんでした"
    );
    let archive = Command::new("xcrun")
        .args(["--sdk", "macosx", "ar", "rcs"])
        .arg(out.join("libmouse_sck.a"))
        .arg(object)
        .status();
    assert!(
        archive.is_ok_and(|s| s.success()),
        "Cannot archive the capture bridge / 連続取得機能を格納できませんでした"
    );
    println!("cargo:rustc-link-search=native={}", out.display());
    println!("cargo:rustc-link-lib=static=mouse_sck");
    for framework in ["Foundation", "CoreGraphics", "CoreMedia", "CoreVideo"] {
        println!("cargo:rustc-link-lib=framework={framework}");
    }
    // ScreenCaptureKit itself is loaded at runtime to preserve the legacy path on older systems.
}
