use std::path::Path;

fn main() {
    let c = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../moonlight-common-c");
    println!("cargo:rerun-if-changed={}", c.display());

    let mut build = cc::Build::new();
    for entry in std::fs::read_dir(c.join("enet")).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|e| e == "c") {
            build.file(path);
        }
    }
    build
        .files(
            [
                "src/RtspParser.c",
                "nanors/rs.c",
                "nanors/deps/obl/oblas_common.c",
                "nanors/deps/obl/oblas_lite.c",
            ]
            .map(|f| c.join(f)),
        )
        .includes(
            [
                "src",
                "enet/include",
                "nanors",
                "nanors/deps",
                "nanors/deps/obl",
            ]
            .map(|d| c.join(d)),
        )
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
    if std::env::var("CARGO_CFG_TARGET_OS").unwrap() == "android" {
        build
            .define("_FORTIFY_SOURCE", "2")
            .flag("-fstack-protector-strong")
            .flag_if_supported("-mbranch-protection=standard");
    }
    if std::env::var("CARGO_CFG_TARGET_ENV").unwrap() == "msvc" {
        build.flag("/guard:cf").flag("/guard:ehcont");
    }
    build.compile("moonlight_common_c");
}
