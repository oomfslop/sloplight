//! What can be launched on this machine, as the signed-in user sees it: every app of the
//! Start menu (the shell's Apps folder: Win32 and Store apps alike) with its icon, and the
//! programs on the PATH. Run as that user (the shell answers per user), prints
//!
//! {"apps":[{"name":..,"id":..,"icon":"<PNG, base64>"}..],
//!  "commands":[{"name":..,"path":..}..]}
//!
//! An app's id is its parsing name in the Apps folder (an AppUserModelID or a path):
//! "shell:AppsFolder\<id>" launches it.
use base64::{Engine, prelude::BASE64_STANDARD};
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    env,
    path::Path,
    ptr::{null, null_mut},
    slice,
};
use windows::{
    Win32::{
        Foundation::{HGLOBAL, SIZE},
        Graphics::{
            Gdi::{DeleteObject, HPALETTE},
            Imaging::{
                CLSID_WICImagingFactory, GUID_ContainerFormatPng, IWICImagingFactory,
                WICBitmapEncoderNoCache, WICBitmapUsePremultipliedAlpha,
            },
        },
        System::{
            Com::{
                CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE,
                CoCreateInstance, CoInitializeEx, CoTaskMemFree,
                StructuredStorage::{CreateStreamOnHGlobal, GetHGlobalFromStream},
            },
            Environment::ExpandEnvironmentStringsW,
            Memory::{GlobalLock, GlobalSize, GlobalUnlock},
        },
        UI::Shell::{
            BHID_EnumItems, FOLDERID_AppsFolder, IEnumShellItems, IShellItem,
            IShellItemImageFactory, KF_FLAG_DEFAULT, SHGetKnownFolderItem, SIGDN,
            SIGDN_NORMALDISPLAY, SIGDN_PARENTRELATIVEPARSING, SIIGBF_ICONONLY, SIIGBF_RESIZETOFIT,
        },
    },
    core::{HSTRING, Interface, Result},
};

pub fn run() -> Result<i32> {
    unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE).ok()? };
    print!(
        "{}",
        json!({ "apps": list_apps().unwrap_or_default(), "commands": list_path_programs() })
    );
    Ok(0)
}

fn list_apps() -> Result<Vec<Value>> {
    let mut apps = Vec::new();
    unsafe {
        let wic: Option<IWICImagingFactory> =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok();
        let folder: IShellItem = SHGetKnownFolderItem(&FOLDERID_AppsFolder, KF_FLAG_DEFAULT, None)?;
        let items: IEnumShellItems = folder.BindToHandler(None, &BHID_EnumItems)?;
        loop {
            let mut item = [None];
            if items.Next(&mut item, None).is_err() {
                break;
            }
            let [Some(item)] = item else { break };
            if let (Ok(name), Ok(id)) = (
                read_name(&item, SIGDN_NORMALDISPLAY),
                read_name(&item, SIGDN_PARENTRELATIVEPARSING),
            ) {
                let icon = wic
                    .as_ref()
                    .and_then(|wic| encode_icon(&item, wic).ok())
                    .unwrap_or_default();
                apps.push(json!({ "name": name, "id": id, "icon": BASE64_STANDARD.encode(icon) }));
            }
        }
    }
    Ok(apps)
}

unsafe fn read_name(item: &IShellItem, kind: SIGDN) -> Result<String> {
    unsafe {
        let name = item.GetDisplayName(kind)?;
        let text = String::from_utf16_lossy(name.as_wide());
        CoTaskMemFree(Some(name.0.cast()));
        Ok(text)
    }
}

unsafe fn encode_icon(item: &IShellItem, wic: &IWICImagingFactory) -> Result<Vec<u8>> {
    unsafe {
        let bitmap = item.cast::<IShellItemImageFactory>()?.GetImage(
            SIZE { cx: 48, cy: 48 },
            SIIGBF_RESIZETOFIT | SIIGBF_ICONONLY,
        )?;
        let source = wic.CreateBitmapFromHBITMAP(
            bitmap,
            HPALETTE::default(),
            WICBitmapUsePremultipliedAlpha,
        );
        _ = DeleteObject(bitmap.into());
        let stream = CreateStreamOnHGlobal(HGLOBAL::default(), true)?;
        let encoder = wic.CreateEncoder(&GUID_ContainerFormatPng, null())?;
        encoder.Initialize(&stream, WICBitmapEncoderNoCache)?;
        let mut frame = None;
        encoder.CreateNewFrame(&mut frame, null_mut())?;
        let frame = frame.unwrap();
        frame.Initialize(None)?;
        frame.WriteSource(&source?, null())?;
        frame.Commit()?;
        encoder.Commit()?;
        let memory = GetHGlobalFromStream(&stream)?;
        let data = GlobalLock(memory);
        if data.is_null() {
            return Err(windows::core::Error::from_thread());
        }
        let png = slice::from_raw_parts(data.cast::<u8>(), GlobalSize(memory)).to_vec();
        _ = GlobalUnlock(memory);
        Ok(png)
    }
}

/// The first one of a name wins, as in a shell
fn list_path_programs() -> Vec<Value> {
    let mut seen = HashSet::new();
    let mut programs = Vec::new();
    for dir in env::split_paths(&env::var_os("PATH").unwrap_or_default()) {
        let Ok(entries) = Path::new(&expand_variables(&dir)).read_dir() else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let (Some(name), Some(extension)) = (path.file_stem(), path.extension()) else {
                continue;
            };
            let name = name.to_string_lossy();
            if extension.eq_ignore_ascii_case("exe")
                && !entry.file_type().is_ok_and(|t| t.is_dir())
                && seen.insert(name.to_lowercase())
            {
                programs.push(json!({ "name": name, "path": path.to_string_lossy() }));
            }
        }
    }
    programs
}

fn expand_variables(path: &Path) -> String {
    let path = HSTRING::from(path);
    let mut expanded = vec![0; 32768];
    let length = unsafe { ExpandEnvironmentStringsW(&path, Some(&mut expanded)) } as usize;
    String::from_utf16_lossy(&expanded[..length.saturating_sub(1)])
}
