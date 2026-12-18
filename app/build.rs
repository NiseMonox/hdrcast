fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        mpv_plugin();
    }
    tauri_build::build()
}

/// macOS: compiles the mpv plugin that keeps the menu bar and the Dock out of the player's full screen
/// (`macos/mpv_hide_menu_bar.m`, docs/design.md §3.1) into `OUT_DIR`, for `src/mpv_plugin.rs` to carry in the binary.
/// Built for HdrCast's own architecture with the compiler Rust links with (`cc`), for the oldest macOS the app runs on
/// (`minimumSystemVersion` in tauri.conf.json).
fn mpv_plugin() {
    use std::path::PathBuf;
    use std::process::Command;

    const SOURCE: &str = "macos/mpv_hide_menu_bar.m";
    println!("cargo:rerun-if-changed={SOURCE}");
    let arch = match std::env::var("CARGO_CFG_TARGET_ARCH").as_deref() {
        Ok("aarch64") => "arm64",
        Ok("x86_64") => "x86_64",
        other => panic!("no mpv plugin for the architecture {other:?}"),
    };
    let out = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR")).join("mpv_hide_menu_bar.so");
    let status = Command::new("cc")
        .args(["-target", &format!("{arch}-apple-macos13.0")])
        .args(["-dynamiclib", "-fobjc-arc", "-O2", "-Wall", "-Wextra", "-framework", "AppKit", "-o"])
        .arg(&out)
        .arg(SOURCE)
        .status()
        .unwrap_or_else(|e| panic!("cc could not be started to build {SOURCE}: {e}"));
    assert!(status.success(), "cc could not build {SOURCE} ({status})");
}
