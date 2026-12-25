use std::path::{Path, PathBuf};
use std::process::Command;
use std::{env, fs};

/// Compares the FFmpeg bindings with the headers of the FFmpeg the server is built with
fn check_ffmpeg_bindings(server: &Path, is_linux: bool) {
    println!("cargo:rerun-if-env-changed=FFMPEG_DIR");
    let Some(ffmpeg) = env::var_os("FFMPEG_DIR") else {
        return;
    };
    println!("cargo:rerun-if-changed={}", ffmpeg.display());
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

/// `NVCC` is the CUDA compiler if it isn't in `CUDA_PATH` or `PATH`, and `NVCC_FLAGS` more options for it
fn compile_cuda_kernels() {
    for variable in ["NVCC", "CUDA_PATH", "NVCC_FLAGS"] {
        println!("cargo:rerun-if-env-changed={variable}");
    }
    let kernels = "src/video/linux/kernels.cu";
    println!("cargo:rerun-if-changed={kernels}");
    let nvcc = env::var_os("NVCC")
        .map(PathBuf::from)
        .or_else(|| {
            let nvcc = Path::new(&env::var_os("CUDA_PATH")?).join("bin/nvcc");
            nvcc.exists().then_some(nvcc)
        })
        .unwrap_or_else(|| "nvcc".into());
    let output = match Command::new(&nvcc).arg("--version").output() {
        Ok(output) => String::from_utf8_lossy(&output.stdout).into_owned(),
        Err(error) => panic!(
            "CUDA not found, running {} failed: {error}. Set NVCC, or build without the cuda feature",
            nvcc.display()
        ),
    };
    let version = output
        .split_once("release ")
        .and_then(|(_, output)| output.split_once(','))
        .and_then(|(version, _)| version.split_once('.'))
        .and_then(|(major, minor)| Some((major.parse().ok()?, minor.parse().ok()?)))
        .unwrap_or_else(|| panic!("no version in the output of {}: {output}", nvcc.display()));

    // https://docs.nvidia.com/cuda/archive/12.0.0/cuda-compiler-driver-nvcc/index.html
    assert!(
        version >= (12, 0),
        "CUDA 12.0 or newer is needed, not {}.{}",
        version.0,
        version.1
    );
    let mut architectures = vec![75, 80, 86, 87, 89, 90];
    // https://docs.nvidia.com/cuda/archive/12.8.0/cuda-compiler-driver-nvcc/index.html
    if version >= (12, 8) {
        architectures.extend([100, 101, 120]);
    }
    // https://docs.nvidia.com/cuda/archive/12.9.0/cuda-compiler-driver-nvcc/index.html
    if version >= (12, 9) {
        architectures.extend([103, 121]);
    }
    // https://docs.nvidia.com/cuda/archive/13.0.0/cuda-compiler-driver-nvcc/index.html
    if version >= (13, 0) {
        architectures.retain(|architecture| *architecture != 101);
        architectures.push(110);
    } else {
        architectures.extend([50, 52, 53, 60, 61, 62, 70, 72]);
    }
    architectures.sort_unstable();
    assert!(
        !cfg!(feature = "cuda-pascal") || ((12, 9)..(13, 0)).contains(&version),
        "release packages need CUDA 12.9 for Pascal (sm_61), not {}.{}",
        version.0,
        version.1
    );

    let status = Command::new(&nvcc)
        .args(["-O3", "-DNDEBUG", "-std=c++17"])
        .args(env::var("NVCC_FLAGS").unwrap_or_default().split_whitespace())
        .args(architectures.iter().map(|architecture| {
            format!("--generate-code=arch=compute_{architecture},code=[compute_{architecture},sm_{architecture}]")
        }))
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
    let name = env::var("PROJECT_NAME").unwrap_or_default();
    let Some(mut resource) = windows_resource::create_version_resource(&name) else {
        return;
    };
    let icon = server.join("sunshine.ico");
    println!("cargo:rerun-if-changed={}", icon.display());
    resource
        .set_icon_with_id(icon.to_str().unwrap(), "SuperDuperAmazing")
        .compile_for("sunshine")
        .unwrap();
}

/// Returns the libraries in the order the linker needs
fn build_pyrowave(server: &Path) -> Vec<String> {
    let source = server.join("third-party/pyrowave");
    println!("cargo:rerun-if-changed={}", source.display());
    let output = get_output("pyrowave");
    cmake::Config::new(source)
        .define("CMAKE_ARCHIVE_OUTPUT_DIRECTORY", &output)
        .build_target("pyrowave-capi")
        .build();
    [
        "pyrowave-capi",
        "pyrowave",
        "granite-vulkan",
        "granite-volk",
        "granite-util",
        "granite-math",
    ]
    .map(|name| format!("{}/lib{name}.a", output.display()))
    .into()
}

/// Only for the server itself: what links the library for other parts of it needs no FFmpeg
fn link_server(server: &Path, os: &str) {
    println!("cargo:rerun-if-env-changed=LDFLAGS");
    for variable in ["INFO_PLIST", "MINHOOK_LIBRARY", "RUSTC_LINKER"] {
        println!("cargo:rerun-if-env-changed={variable}");
        if let Ok(path) = env::var(variable)
            && Path::new(&path).is_absolute()
        {
            println!("cargo:rerun-if-changed={path}");
        }
    }
    let Some(ffmpeg) = env::var_os("FFMPEG_DIR") else {
        return;
    };
    let mut arguments: Vec<String> = [
        "avcodec",
        "swscale",
        "avutil",
        "cbs",
        "SvtAv1Enc",
        "x264",
        "x265",
        "hdr10plus",
    ]
    .iter()
    .map(|name| Path::new(&ffmpeg).join(format!("lib/lib{name}.a")))
    .filter(|library| library.exists())
    .map(|library| library.to_str().unwrap().into())
    .collect();
    if cfg!(feature = "pyrowave") {
        arguments.extend(build_pyrowave(server));
    }
    match (os, env::var("MINHOOK_LIBRARY"), env::var("INFO_PLIST")) {
        ("windows", Ok(minhook), _) => arguments.push(minhook),
        ("windows", ..) => arguments.push("-lMinHook".into()),
        ("macos", _, Ok(plist)) => {
            arguments.push(format!("-Wl,-sectcreate,__TEXT,__info_plist,{plist}"))
        }
        ("linux", ..) => {
            let compatibility = server.join("src/platform/linux/libva_compat.c");
            println!("cargo:rerun-if-changed={}", compatibility.display());
            cc::Build::new()
                .file(compatibility)
                .cargo_metadata(false)
                .compile("va_compat");
            arguments.push(get_output("libva_compat.a").to_str().unwrap().into());
        }
        _ => {}
    }
    let mut add = |more: &str| arguments.extend(more.split_whitespace().map(String::from));
    match os {
        "windows" => {
            add(&env::var("LDFLAGS").unwrap_or_default());
            add("-Wl,-Bstatic -lvpl");
            // The ARM64 toolchain has the runtime libraries of LLVM instead of GCC's
            add(if env::var("CARGO_CFG_TARGET_ABI").unwrap() == "llvm" {
                "-lc++ -lunwind"
            } else {
                "-lstdc++ -lgcc -lgcc_eh"
            });
            add("-lssp -lwinpthread -lmingw32 -lmingwex -Wl,-Bdynamic");
            add("-lmsvcrt -lkernel32 -luser32 -ladvapi32 -lgdi32 -lshell32 -lntdll -lbcrypt");
            add("-lole32 -luuid -ld3d11 -ldxgi -lmfplat -lstrmiids -lmfuuid");
        }
        "macos" => {
            // Packaging changes the paths of the libraries
            add("-lc++ -Wl,-headerpad_max_install_names");
            for framework in [
                "AppKit",
                "ApplicationServices",
                "AudioToolbox",
                "AudioUnit",
                "AVFoundation",
                "CoreAudio",
                "CoreFoundation",
                "CoreMedia",
                "CoreVideo",
                "Foundation",
                "VideoToolbox",
            ] {
                add(&format!("-framework {framework}"));
            }
        }
        _ => {
            // CUDA can need an older compiler, whose static library lacks symbols that objects from
            // the system's compiler use
            add(if cfg!(feature = "cuda") {
                "-lstdc++"
            } else {
                "-Wl,-Bstatic -lstdc++ -Wl,-Bdynamic"
            });
            add("-lnuma -lva -lva-drm -lva-x11 -lX11 -lm -lgcc -lc");
            // Rust can default to LLD, which refuses text relocations. x264 has some.
            add("-fuse-ld=bfd");
            if cfg!(feature = "steamos") {
                add("-Wl,-rpath,$ORIGIN/../lib,--disable-new-dtags");
            }
        }
    }
    if os != "macos" {
        // These libraries come after libgcc and the C library
        arguments.insert(0, "-Wl,--start-group".into());
        arguments.push("-Wl,--end-group".into());
    }
    for argument in arguments {
        println!("cargo:rustc-link-arg-bin=sunshine={argument}");
    }
}

fn main() {
    embed_web_ui();
    let server = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../server");
    compile_windows_resource(&server);
    let os = env::var("CARGO_CFG_TARGET_OS").unwrap();
    let is_linux = os == "linux";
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
    if is_linux {
        // Else Rust's panics make the programs need libgcc_s.so
        println!("cargo:rustc-link-lib=static:-bundle=gcc_eh");
    }
    link_server(&server, &os);
}
