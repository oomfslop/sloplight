//! Registers the Vulkan layer that shows games an HDR display while streaming

use std::path::{Path, PathBuf};

use log::warn;
use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_NO_MORE_ITEMS, ERROR_SUCCESS};
use windows::Win32::System::Registry::{
    HKEY, HKEY_LOCAL_MACHINE, KEY_QUERY_VALUE, KEY_SET_VALUE, KEY_WOW64_32KEY, KEY_WOW64_64KEY,
    REG_DWORD, REG_OPTION_NON_VOLATILE, REG_SAM_FLAGS, REG_VALUE_TYPE, RegCloseKey,
    RegCreateKeyExW, RegDeleteValueW, RegEnumValueW, RegOpenKeyExW, RegQueryValueExW,
    RegSetValueExW,
};
use windows::core::{HSTRING, PCWSTR, PWSTR, w};

use crate::{settings, win};

const KEY: PCWSTR = w!(r"SOFTWARE\Khronos\Vulkan\ImplicitLayers");

/// One for each architecture, in its registry view
struct Layer {
    view: REG_SAM_FLAGS,
    manifest: &'static str,
    library: &'static str,
}

const LAYERS: [Layer; 2] = [
    Layer {
        view: KEY_WOW64_64KEY,
        manifest: "VkLayer_sunshine_hdr.json",
        library: "VkLayer_sunshine_hdr.dll",
    },
    Layer {
        view: KEY_WOW64_32KEY,
        manifest: "VkLayer_sunshine_hdr_x86.json",
        library: "VkLayer_sunshine_hdr_x86.dll",
    },
];

struct Key(HKEY);

impl Drop for Key {
    fn drop(&mut self) {
        let _ = unsafe { RegCloseKey(self.0) };
    }
}

impl Layer {
    fn get_manifest(&self) -> Option<PathBuf> {
        let executable = std::env::current_exe().ok()?;
        let directory = executable.parent()?.join(r"drivers\sunshine\vulkan-layer");
        Some(directory.join(self.manifest))
    }

    fn has_payload(&self) -> bool {
        self.get_manifest().is_some_and(|manifest| {
            manifest.is_file() && manifest.with_file_name(self.library).is_file()
        })
    }

    /// None if there is no such key
    fn open_key(&self, access: REG_SAM_FLAGS) -> Result<Option<Key>, u32> {
        let mut key = HKEY::default();
        let access = access | self.view;
        match unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, KEY, None, access, &mut key) } {
            ERROR_SUCCESS => Ok(Some(Key(key))),
            ERROR_FILE_NOT_FOUND => Ok(None),
            error => Err(error.0),
        }
    }

    fn is_registered(&self) -> bool {
        let Ok(Some(key)) = self.open_key(KEY_QUERY_VALUE) else {
            return false;
        };
        let Some(manifest) = self.get_manifest().filter(|_| self.has_payload()) else {
            return false;
        };
        let mut kind = REG_VALUE_TYPE::default();
        let mut value = 1u32;
        let mut size = size_of_val(&value) as u32;
        let status = unsafe {
            RegQueryValueExW(
                key.0,
                &HSTRING::from(manifest.as_path()),
                None,
                Some(&mut kind),
                Some((&raw mut value).cast()),
                Some(&mut size),
            )
        };
        status == ERROR_SUCCESS && kind == REG_DWORD && value == 0
    }

    /// Our manifests only, also those of old installations. Other layers share the key.
    fn unregister(&self) -> bool {
        let key = match self.open_key(KEY_QUERY_VALUE | KEY_SET_VALUE) {
            Ok(Some(key)) => key,
            Ok(None) => return true,
            Err(_) => return false,
        };
        let mut is_complete = true;
        let mut ours = Vec::new();
        let mut name = vec![0u16; 32768];
        for index in 0.. {
            let mut length = name.len() as u32;
            let status = unsafe {
                RegEnumValueW(
                    key.0,
                    index,
                    Some(PWSTR(name.as_mut_ptr())),
                    &mut length,
                    None,
                    None,
                    None,
                    None,
                )
            };
            if status != ERROR_SUCCESS {
                is_complete = status == ERROR_NO_MORE_ITEMS;
                break;
            }
            let path = HSTRING::from_wide(&name[..length as usize]);
            let leaf = Path::new(&path.to_os_string()).file_name().map(|leaf| {
                LAYERS
                    .iter()
                    .any(|layer| leaf.eq_ignore_ascii_case(layer.manifest))
            });
            if leaf == Some(true) {
                ours.push(path);
            }
        }
        for path in ours {
            is_complete &= unsafe { RegDeleteValueW(key.0, &path) } == ERROR_SUCCESS;
        }
        is_complete
    }

    fn register(&self) -> Result<(), u32> {
        // 0 enables the layer
        let value = 0u32.to_ne_bytes();
        let manifest = self.get_manifest().ok_or(ERROR_FILE_NOT_FOUND.0)?;
        unsafe {
            let mut key = HKEY::default();
            let status = RegCreateKeyExW(
                HKEY_LOCAL_MACHINE,
                KEY,
                None,
                None,
                REG_OPTION_NON_VOLATILE,
                KEY_SET_VALUE | self.view,
                None,
                &mut key,
                None,
            );
            if status != ERROR_SUCCESS {
                return Err(status.0);
            }
            let key = Key(key);
            let name = HSTRING::from(manifest.as_path());
            match RegSetValueExW(key.0, &name, None, REG_DWORD, Some(&value)) {
                ERROR_SUCCESS => Ok(()),
                status => Err(status.0),
            }
        }
    }
}

pub fn is_registered() -> bool {
    LAYERS.iter().all(Layer::is_registered)
}

/// For the whole system, which takes administrative rights. True if it's as wanted.
pub fn set_registered(enabled: bool) -> bool {
    if !enabled {
        // Both, as one can be left of a partial installation
        return LAYERS
            .iter()
            .fold(true, |ok, layer| layer.unregister() && ok);
    }
    if is_registered() {
        return true;
    }
    // Before a working old registration is removed
    if let Some(layer) = LAYERS.iter().find(|layer| !layer.has_payload()) {
        warn!(
            "Vulkan HDR layer payload missing; cannot register: {}",
            layer.manifest
        );
        return false;
    }
    let mut is_complete = true;
    for layer in &LAYERS {
        if !layer.unregister() {
            is_complete = false;
        } else if let Err(error) = layer.register() {
            warn!(
                "Failed to register Vulkan HDR layer {} [{error:#x}]",
                layer.manifest
            );
            is_complete = false;
        }
    }
    is_complete
}

/// Makes the registration match the settings: the installer always registers it, or failed to
#[unsafe(no_mangle)]
extern "C" fn rust_vulkan_hdr_layer_reconcile() {
    if win::is_running_as_system() {
        set_registered(settings::get().video.dd.vulkan_hdr_layer);
    }
}
