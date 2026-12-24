//! Finding a GPU by its name, identity or output

use log::error;
use windows::Win32::Devices::DeviceAndDriverInstallation::{
    CM_Get_Device_Interface_PropertyW, CR_SUCCESS,
};
use windows::Win32::Devices::Display::{
    DISPLAYCONFIG_ADAPTER_NAME, DISPLAYCONFIG_DEVICE_INFO_GET_ADAPTER_NAME,
    DisplayConfigGetDeviceInfo,
};
use windows::Win32::Devices::Properties::{
    DEVPKEY_Device_InstanceId, DEVPROP_TYPE_STRING, DEVPROPTYPE,
};
use windows::Win32::Foundation::LUID;
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ADAPTER_DESC1, DXGI_ADAPTER_FLAG_SOFTWARE, IDXGIFactory1,
};
use windows::core::PCWSTR;

use super::output::{enumerate_adapters, enumerate_outputs, to_string};
use crate::settings;
use crate::video::backend::AdapterId;

/// Why there is no adapter
#[repr(i32)]
#[derive(Clone, Copy, PartialEq)]
pub enum Unresolved {
    /// None is configured
    Automatic = 0,
    NotFound = 2,
    /// Windows failed to tell
    Unknown,
    Ambiguous,
}

impl Unresolved {
    pub fn get_name(self) -> &'static str {
        match self {
            Self::Automatic => "automatic",
            Self::NotFound => "not-found",
            Self::Unknown => "unknown",
            Self::Ambiguous => "ambiguous",
        }
    }
}

/// A GPU, never a software one
pub struct Adapter {
    pub id: AdapterId,
    pub description: String,
    /// The device instance, which stays the same between boots. Empty if it's not known: the GPU
    /// can still be found by its name.
    pub pnp_id: String,
    pub details: DXGI_ADAPTER_DESC1,
}

impl Adapter {
    fn new(details: DXGI_ADAPTER_DESC1) -> Self {
        Self {
            id: details.AdapterLuid.into(),
            description: to_string(&details.Description),
            pnp_id: query_pnp_id(details.AdapterLuid).unwrap_or_default(),
            details,
        }
    }

    pub fn is_nvidia(&self) -> bool {
        self.details.VendorId == 0x10DE
    }
}

pub fn has_nvidia_gpu() -> bool {
    enumerate().0.iter().any(Adapter::is_nvidia)
}

fn query_pnp_id(adapter: LUID) -> Option<String> {
    let mut name = DISPLAYCONFIG_ADAPTER_NAME::default();
    name.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_ADAPTER_NAME;
    name.header.size = size_of_val(&name) as u32;
    name.header.adapterId = adapter;
    if unsafe { DisplayConfigGetDeviceInfo(&mut name.header) } != 0
        || !name.adapterDevicePath.contains(&0)
    {
        return None;
    }
    let mut id = [0u16; 512];
    let mut size = size_of_val(&id) as u32;
    let mut kind = DEVPROPTYPE::default();
    let result = unsafe {
        CM_Get_Device_Interface_PropertyW(
            PCWSTR(name.adapterDevicePath.as_ptr()),
            &DEVPKEY_Device_InstanceId,
            &mut kind,
            Some(id.as_mut_ptr().cast()),
            &mut size,
            0,
        )
    };
    (result == CR_SUCCESS && kind == DEVPROP_TYPE_STRING)
        .then(|| to_string(&id))
        .filter(|id| !id.is_empty())
}

/// The GPUs, and whether these are all of them
pub fn enumerate() -> (Vec<Adapter>, bool) {
    let factory: IDXGIFactory1 = match unsafe { CreateDXGIFactory1() } {
        Ok(factory) => factory,
        Err(e) => {
            error!("Failed to create DXGIFactory1: {e}");
            return (Vec::new(), false);
        }
    };
    let mut is_complete = true;
    let adapters = enumerate_adapters(&factory)
        .filter_map(|adapter| {
            let details = adapter.and_then(|adapter| unsafe { adapter.GetDesc1() });
            is_complete &= details.is_ok();
            details.ok()
        })
        .filter(|details| details.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 == 0)
        .map(Adapter::new)
        .collect();
    (adapters, is_complete)
}

/// With an identity there has to be exactly one, else the first one of the name is taken
pub fn resolve(name: &str, pnp_id: &str) -> Result<Adapter, Unresolved> {
    if name.is_empty() && pnp_id.is_empty() {
        return Err(Unresolved::Automatic);
    }
    let (adapters, mut is_complete) = enumerate();
    if !pnp_id.is_empty() {
        is_complete &= adapters.iter().all(|adapter| !adapter.pnp_id.is_empty());
    }
    let mut matches = adapters.into_iter().filter(|adapter| {
        if pnp_id.is_empty() {
            adapter.description == name
        } else {
            adapter.pnp_id.eq_ignore_ascii_case(pnp_id)
        }
    });
    let Some(adapter) = matches.next() else {
        return Err(if is_complete {
            Unresolved::NotFound
        } else {
            Unresolved::Unknown
        });
    };
    if !pnp_id.is_empty() && matches.next().is_some() {
        return Err(Unresolved::Ambiguous);
    }
    Ok(adapter)
}

/// The one from the settings
pub fn resolve_configured() -> Result<Adapter, Unresolved> {
    let video = settings::get().video;
    resolve(&video.adapter_name.to_str(), &video.adapter_pnp_id.to_str())
}

/// The one from the settings, or the one with the most memory if none is set
pub fn resolve_preferred() -> Result<Adapter, Unresolved> {
    match resolve_configured() {
        Err(Unresolved::Automatic) => {}
        resolved => return resolved,
    }
    let (adapters, is_complete) = enumerate();
    if !is_complete {
        return Err(Unresolved::Unknown);
    }
    adapters
        .into_iter()
        .rev()
        .max_by_key(|adapter| {
            let details = &adapter.details;
            (details.DedicatedVideoMemory, details.SharedSystemMemory)
        })
        .ok_or(Unresolved::NotFound)
}

/// The one an output is on, by its GDI name
pub fn resolve_output(name: &str) -> Result<Adapter, Unresolved> {
    if name.is_empty() {
        return Err(Unresolved::NotFound);
    }
    let factory: IDXGIFactory1 =
        unsafe { CreateDXGIFactory1() }.map_err(|_| Unresolved::Unknown)?;
    let mut is_complete = true;
    for adapter in enumerate_adapters(&factory) {
        let described = adapter.and_then(|adapter| Ok((unsafe { adapter.GetDesc1() }?, adapter)));
        let Ok((details, adapter)) = described else {
            is_complete = false;
            continue;
        };
        if details.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0 {
            continue;
        }
        for output in enumerate_outputs(&adapter) {
            match output.and_then(|output| unsafe { output.GetDesc() }) {
                Ok(output) if to_string(&output.DeviceName).eq_ignore_ascii_case(name) => {
                    return Ok(Adapter::new(details));
                }
                Ok(_) => {}
                Err(_) => is_complete = false,
            }
        }
    }
    Err(if is_complete {
        Unresolved::NotFound
    } else {
        Unresolved::Unknown
    })
}
