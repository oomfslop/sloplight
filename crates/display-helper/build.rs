use std::{env, path::Path, process::Command};

fn main() {
    println!("cargo::rerun-if-env-changed=SUNSHINE_VERSIONINFO_DIR");
    let Ok(dir) = env::var("SUNSHINE_VERSIONINFO_DIR") else {
        return;
    };
    println!("cargo::rerun-if-changed={dir}");
    let object = Path::new(&env::var("OUT_DIR").unwrap()).join("sunshine_display_helper.o");
    let status = Command::new("windres")
        .current_dir(&dir)
        .arg("sunshine_display_helper_versioninfo.rc")
        .arg(&object)
        .status()
        .unwrap();
    assert!(status.success());
    println!(
        "cargo::rustc-link-arg-bin=sunshine_display_helper={}",
        object.display()
    );
}
