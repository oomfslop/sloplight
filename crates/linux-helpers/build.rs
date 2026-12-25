fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").unwrap() == "linux" {
        // Else Rust's panics make the programs need libgcc_s.so
        println!("cargo:rustc-link-lib=static:-bundle=gcc_eh");
    }
}
