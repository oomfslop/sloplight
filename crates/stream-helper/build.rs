use std::path::Path;

fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").unwrap() != "macos" {
        return;
    }
    let pyrowave = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../client/pyrowave/pyrowave/metal");
    println!("cargo:rerun-if-changed={}", pyrowave.display());

    cc::Build::new()
        .cpp(true)
        .std("c++17")
        .files(["pyrowave_common.mm", "pyrowave_decoder.mm", "pyrowave_bitstream.cpp"].map(|f| pyrowave.join(f)))
        .include(&pyrowave)
        // Upstream builds the Metal port with ARC
        .flag("-fobjc-arc")
        .compile("pyrowave");
    for framework in ["Metal", "IOSurface", "Foundation"] {
        println!("cargo:rustc-link-lib=framework={framework}");
    }
}
