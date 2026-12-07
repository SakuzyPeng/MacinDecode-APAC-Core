fn main() {
    // The source checkout and published package both expose the C bridge.
    let packaged_bridge = std::path::Path::new("native/audio_toolbox.c");
    let bridge = if packaged_bridge.is_file() {
        packaged_bridge
    } else {
        std::path::Path::new("../../native/audio_toolbox.c")
    };
    println!("cargo:rerun-if-changed={}", bridge.display());
    // APAC_NATIVE_RUST_CHECK=1 type-checks the Rust side from a non-macOS host
    // (`cargo check --target aarch64-apple-darwin`); it never links a binary.
    println!("cargo:rerun-if-env-changed=APAC_NATIVE_RUST_CHECK");
    let check_only = std::env::var_os("APAC_NATIVE_RUST_CHECK").is_some();
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") && !check_only {
        cc::Build::new()
            .file(bridge)
            .flag("-std=c11")
            .warnings(true)
            .compile("apac_audio_toolbox");
        println!("cargo:rustc-link-lib=framework=AudioToolbox");
        println!("cargo:rustc-link-lib=framework=CoreFoundation");
    }
}
