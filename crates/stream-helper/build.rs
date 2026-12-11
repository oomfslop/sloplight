use std::path::Path;

fn main() {
    #[cfg(windows)]
    {
        winresource::WindowsResource::new()
            .set_icon("../launcher/assets/moonlight.ico")
            .set_manifest_file("assets/Moonlight.exe.manifest")
            .compile()
            .unwrap();
    }
    #[cfg(not(target_os = "macos"))]
    compile_vulkan_shader();
    if std::env::var("CARGO_CFG_TARGET_OS").unwrap() != "macos" {
        return;
    }
    let pyrowave = Path::new(env!("CARGO_MANIFEST_DIR")).join("pyrowave");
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

#[cfg(not(target_os = "macos"))]
fn compile_vulkan_shader() {
    use naga::back::spv;
    use naga::valid::{Capabilities, ValidationFlags, Validator};

    println!("cargo:rerun-if-changed=src/video/vulkan.wgsl");
    let source = std::fs::read_to_string("src/video/vulkan.wgsl").unwrap();
    let module = naga::front::wgsl::parse_str(&source).unwrap_or_else(|e| panic!("{}", e.emit_to_string(&source)));
    let info = Validator::new(ValidationFlags::all(), Capabilities::IMMEDIATES)
        .validate(&module)
        .unwrap_or_else(|e| panic!("{}", e.emit_to_string(&source)));
    let mut options = spv::Options::default();
    // Y goes down, as in Vulkan
    options.flags.remove(spv::WriterFlags::ADJUST_COORDINATE_SPACE);
    let code = spv::write_vec(&module, &info, &options, None).unwrap();
    let bytes: Vec<u8> = code.into_iter().flat_map(u32::to_ne_bytes).collect();
    std::fs::write(Path::new(&std::env::var("OUT_DIR").unwrap()).join("vulkan.spv"), bytes).unwrap();
}
