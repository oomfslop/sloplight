use std::path::{Path, PathBuf};
use std::process::Command;
use std::{env, fs};

/// Compares the FFmpeg bindings with the headers of the FFmpeg the server is built with
fn check_ffmpeg_bindings(server: &Path, is_linux: bool) {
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
    let mut bindings = String::new();
    let mut read = |path| {
        println!("cargo:rerun-if-changed={path}");
        bindings += &fs::read_to_string(path).unwrap();
    };
    read("src/video/ffmpeg/sys.rs");
    if is_linux {
        read("src/video/ffmpeg/linux.rs");
        code += "#include <ffnvcodec/dynlink_cuda.h>\n\
                 #include <libavutil/hwcontext_cuda.h>\n\
                 #include <libavutil/hwcontext_vaapi.h>\n\
                 #include <libavutil/hwcontext_vulkan.h>\n";
    }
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
    let third_party = server.join("third-party");
    cc::Build::new()
        .file(check)
        .include(Path::new(&ffmpeg).join("include"))
        .include(third_party.join("nv-codec-headers/include"))
        // Not in every checkout, those of the system may be too old
        .include(third_party.join("build-deps/third-party/FFmpeg/Vulkan-Headers/include"))
        .warnings(false)
        .flag_if_supported("-Wno-deprecated-declarations")
        .cargo_metadata(false)
        .compile("ffmpeg_check");
}

fn get_output(name: &str) -> PathBuf {
    Path::new(&env::var_os("OUT_DIR").unwrap()).join(name)
}

fn compile_shader(server: &Path, name: &str) {
    let source = server
        .join("src_assets/linux/assets/shaders/vulkan")
        .join(name)
        .with_extension("comp");
    println!("cargo:rerun-if-changed={}", source.display());
    let compile = |compiler: &str, flag: &str| {
        Command::new(compiler)
            .arg(flag)
            .arg(&source)
            .arg("-o")
            .arg(get_output(name).with_extension("spv"))
            .status()
    };
    let status = compile("glslc", "-O")
        .or_else(|_| compile("glslangValidator", "-V"))
        .expect("glslc or glslangValidator is needed for the Vulkan shaders");
    assert!(status.success(), "compiling {} failed", source.display());
}

/// `NVCC` is the CUDA compiler, and `NVCC_FLAGS` what it's run with
fn compile_cuda_kernels() {
    println!("cargo:rerun-if-env-changed=NVCC");
    println!("cargo:rerun-if-env-changed=NVCC_FLAGS");
    let kernels = "src/video/linux/kernels.cu";
    println!("cargo:rerun-if-changed={kernels}");
    let flags = env::var("NVCC_FLAGS").unwrap_or_default();
    let status = Command::new(env::var_os("NVCC").expect("NVCC is needed for the cuda feature"))
        .args(flags.split_whitespace())
        .args(["-fatbin", kernels, "-o"])
        .arg(get_output("kernels.fatbin"))
        .status()
        .unwrap();
    assert!(status.success(), "compiling {kernels} failed");
}

/// Writes the files of the built web UI in $WEB_UI_DIR as `FILES`, none without it
fn embed_web_ui() {
    fn list_files(directory: &Path, files: &mut Vec<PathBuf>) {
        for entry in fs::read_dir(directory).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                list_files(&path, files);
            } else {
                files.push(path);
            }
        }
    }
    println!("cargo:rerun-if-env-changed=WEB_UI_DIR");
    let mut entries = Vec::new();
    if let Some(directory) = env::var_os("WEB_UI_DIR").map(PathBuf::from) {
        println!("cargo:rerun-if-changed={}", directory.display());
        let mut files = Vec::new();
        list_files(&directory, &mut files);
        for file in files {
            let name = file.strip_prefix(&directory).unwrap().to_str().unwrap();
            entries.push((name.replace('\\', "/"), file));
        }
        entries.sort();
        assert!(
            entries.iter().any(|(name, _)| name == "index.html"),
            "no built web UI in {}",
            directory.display()
        );
    }
    let entries: String = entries
        .iter()
        .map(|(name, path)| format!("({name:?}, include_bytes!({path:?})),\n"))
        .collect();
    let code = format!("static FILES: &[(&str, &[u8])] = &[{entries}];\n");
    fs::write(get_output("web_ui.rs"), code).unwrap();
}

fn compile_windows_resource(server: &Path) {
    println!("cargo:rerun-if-env-changed=RESOURCE_DIR");
    let name = env::var("PROJECT_NAME").unwrap_or_default();
    let Some(mut resource) = windows_resource::create_version_resource(&name) else {
        return;
    };
    let icon = server.join("sunshine.ico");
    println!("cargo:rerun-if-changed={}", icon.display());
    resource
        .set_icon_with_id(icon.to_str().unwrap(), "SuperDuperAmazing")
        .set_output_directory(&env::var("RESOURCE_DIR").unwrap())
        .compile()
        .unwrap();
}

fn main() {
    embed_web_ui();
    let server = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../server");
    compile_windows_resource(&server);
    let is_linux = env::var("CARGO_CFG_TARGET_OS").unwrap() == "linux";
    check_ffmpeg_bindings(&server, is_linux);
    if is_linux {
        println!("cargo:rerun-if-env-changed=TRUEHDR_RUNTIME_DIR");
        if cfg!(feature = "cuda") {
            compile_cuda_kernels();
        }
        if cfg!(feature = "vulkan") {
            compile_shader(&server, "rgb2yuv");
        }
        if cfg!(feature = "pyrowave") {
            compile_shader(&server, "pyrowave");
        }
    }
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
