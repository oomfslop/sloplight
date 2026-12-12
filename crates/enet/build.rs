use std::path::Path;

fn main() {
    let enet = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../moonlight-common-c/enet");
    println!("cargo:rerun-if-changed={}", enet.display());

    let mut build = cc::Build::new();
    for entry in std::fs::read_dir(&enet).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|e| e == "c") {
            build.file(path);
        }
    }
    build
        .include(enet.join("include"))
        .define("HAS_SOCKLEN_T", None)
        .define(
            if std::env::var("PROFILE").unwrap() == "debug" {
                "LC_DEBUG"
            } else {
                "NDEBUG"
            },
            None,
        )
        .flag_if_supported("-Wno-unused-parameter");
    if std::env::var("CARGO_CFG_TARGET_OS").unwrap() == "windows" {
        build
            .define("HAS_QOS_FLOWID", None)
            .define("HAS_PQOS_FLOWID", None);
    }
    if std::env::var("CARGO_CFG_TARGET_OS").unwrap() == "android" {
        build
            .define("_FORTIFY_SOURCE", "2")
            .flag("-fstack-protector-strong")
            .flag_if_supported("-mbranch-protection=standard");
    }
    if std::env::var("CARGO_CFG_TARGET_ENV").unwrap() == "msvc" {
        build.flag("/guard:cf");
    }
    build.compile("enet");
}
