use std::env;

use winresource::{VersionInfo, WindowsResource};

/// None without `PROJECT_FILE_VERSION`, in builds that aren't packaged
pub fn create_version_resource(name: &str) -> Option<WindowsResource> {
    for variable in ["PROJECT_FILE_VERSION", "PROJECT_VERSION", "PUBLISHER_NAME"] {
        println!("cargo::rerun-if-env-changed={variable}");
    }
    let numbers = env::var("PROJECT_FILE_VERSION").ok()?;
    let numbers = numbers
        .split('.')
        .fold(0, |all, number| all << 16 | u64::from(number.parse::<u16>().unwrap()));
    let version = env::var("PROJECT_VERSION").unwrap();
    let mut resource = WindowsResource::new();
    resource
        .set_version_info(VersionInfo::FILEVERSION, numbers)
        .set_version_info(VersionInfo::PRODUCTVERSION, numbers)
        .set_version_info(VersionInfo::FILEOS, 0x4)
        .set_version_info(VersionInfo::FILEFLAGSMASK, 0)
        .set_language(0x409)
        .set("CompanyName", &env::var("PUBLISHER_NAME").unwrap())
        .set("FileDescription", name)
        .set("FileVersion", &version)
        .set("InternalName", name)
        .set("LegalCopyright", "https://raw.githubusercontent.com/LizardByte/Sunshine/master/LICENSE")
        .set("ProductName", name)
        .set("ProductVersion", &version);
    Some(resource)
}

pub fn compile_version_resource(binary: &str) {
    if let Some(mut resource) = create_version_resource(binary) {
        resource
            .set("OriginalFilename", &format!("{binary}.exe"))
            .compile_for(binary)
            .unwrap();
    }
}
