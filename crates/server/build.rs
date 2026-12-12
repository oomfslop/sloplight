use std::path::Path;

fn main() {
    let server = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../server");
    let rswrapper = server.join("src/rswrapper.c");
    println!("cargo:rerun-if-changed={}", rswrapper.display());
    cc::Build::new()
        .file(rswrapper)
        .include(server.join("third-party/nanors/deps/obl"))
        .flag_if_supported("-ftree-vectorize")
        .flag_if_supported("-funroll-loops")
        .warnings(false)
        .compile("rswrapper");
}
