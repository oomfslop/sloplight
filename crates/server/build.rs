use std::path::Path;
use std::{env, fs};

/// Compares the FFmpeg bindings with the headers of the FFmpeg the server is built with
fn check_ffmpeg_bindings() {
    let bindings = "src/video/ffmpeg/sys.rs";
    println!("cargo:rerun-if-changed={bindings}");
    println!("cargo:rerun-if-env-changed=FFMPEG_DIR");
    let Some(ffmpeg) = env::var_os("FFMPEG_DIR") else {
        return;
    };
    let mut code = String::from(
        "#include <stddef.h>\n\
         #include <libavcodec/avcodec.h>\n\
         #include <libavcodec/cbs_h264.h>\n\
         #include <libavcodec/cbs_h265.h>\n\
         #include <libavutil/hwcontext.h>\n\
         #include <libavutil/mastering_display_metadata.h>\n\
         #include <libavutil/pixdesc.h>\n\
         #include <libswscale/swscale.h>\n",
    );
    let bindings = fs::read_to_string(bindings).unwrap();
    for item in bindings.split(';') {
        let item = item.trim();
        let expression = if let Some(constant) = item.strip_prefix("pub const ") {
            let (name, value) = constant.split_once(':').unwrap();
            format!("{name} == {}", value.split_once('=').unwrap().1)
        } else if let Some((_, layout)) = item.split_once("[\"") {
            let (label, value) = layout.split_once("\"]").unwrap();
            if label.contains("__bindgen") {
                continue;
            }
            let value = value
                .rsplit_once(" - ")
                .unwrap()
                .1
                .trim_end_matches("usize]");
            if let Some(structure) = label.strip_prefix("Size of ") {
                format!("sizeof(struct {structure}) == {value}")
            } else if let Some(field) = label.strip_prefix("Offset of field: ") {
                let (structure, field) = field.split_once("::").unwrap();
                let field = field.trim_end_matches('_');
                format!("offsetof(struct {structure}, {field}) == {value}")
            } else {
                continue;
            }
        } else {
            continue;
        };
        code += &format!("_Static_assert({expression}, \"generate the bindings again\");\n");
    }
    let check = Path::new(&env::var_os("OUT_DIR").unwrap()).join("ffmpeg_check.c");
    fs::write(&check, code).unwrap();
    cc::Build::new()
        .file(check)
        .include(Path::new(&ffmpeg).join("include"))
        .warnings(false)
        .flag_if_supported("-Wno-deprecated-declarations")
        .cargo_metadata(false)
        .compile("ffmpeg_check");
}

fn main() {
    check_ffmpeg_bindings();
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
