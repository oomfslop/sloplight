use std::{env, path::Path, process::Command};

fn main() {
    println!("cargo::rerun-if-env-changed=SUNSHINE_VERSIONINFO_DIR");
    let Ok(dir) = env::var("SUNSHINE_VERSIONINFO_DIR") else {
        return;
    };
    let out = env::var("OUT_DIR").unwrap();
    println!("cargo::rerun-if-changed={dir}");
    for tool in [
        "audio-info",
        "dxgi-info",
        "sloplight_launchables",
        "sunshine_end_stream_hotkey",
        "sunshinesvc",
    ] {
        let object = Path::new(&out).join(format!("{tool}.o"));
        let status = Command::new("windres")
            .current_dir(&dir)
            .arg(format!("{tool}_versioninfo.rc"))
            .arg(&object)
            .status()
            .unwrap();
        assert!(status.success());
        println!("cargo::rustc-link-arg-bin={tool}={}", object.display());
    }
}
