//! Finding the output to capture

use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt as _;
use std::thread::sleep;
use std::time::Duration;

use log::{debug, error, info, warn};
use parking_lot::Mutex;
use windows::Win32::Foundation::{E_ACCESSDENIED, HMODULE, LUID};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL, D3D_FEATURE_LEVEL_9_1, D3D_FEATURE_LEVEL_9_2,
    D3D_FEATURE_LEVEL_9_3, D3D_FEATURE_LEVEL_10_0, D3D_FEATURE_LEVEL_10_1, D3D_FEATURE_LEVEL_11_0,
    D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_FLAG, D3D11_SDK_VERSION, D3D11CreateDevice, ID3D11Device,
    ID3D11DeviceContext,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020;
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ADAPTER_DESC1, DXGI_ERROR_NOT_FOUND, DXGI_OUTPUT_DESC, IDXGIAdapter1,
    IDXGIFactory1, IDXGIOutput, IDXGIOutput1, IDXGIOutput6,
};
use windows::Win32::System::Power::{ES_DISPLAY_REQUIRED, SetThreadExecutionState};
use windows::core::{Interface as _, Result};

use super::ffi::host;
use super::sync_thread_desktop;
use crate::settings;
use crate::video::backend::AdapterId;

pub fn to_string(wide: &[u16]) -> String {
    let length = wide.iter().position(|&c| c == 0).unwrap_or(wide.len());
    OsString::from_wide(&wide[..length])
        .to_string_lossy()
        .into_owned()
}

impl From<LUID> for AdapterId {
    fn from(luid: LUID) -> Self {
        Self {
            high: luid.HighPart,
            low: luid.LowPart,
        }
    }
}

pub fn create_device(
    adapter: &IDXGIAdapter1,
    flags: D3D11_CREATE_DEVICE_FLAG,
) -> Result<(ID3D11Device, ID3D11DeviceContext, D3D_FEATURE_LEVEL)> {
    let levels = [
        D3D_FEATURE_LEVEL_11_1,
        D3D_FEATURE_LEVEL_11_0,
        D3D_FEATURE_LEVEL_10_1,
        D3D_FEATURE_LEVEL_10_0,
        D3D_FEATURE_LEVEL_9_3,
        D3D_FEATURE_LEVEL_9_2,
        D3D_FEATURE_LEVEL_9_1,
    ];
    let mut device = None;
    let mut context = None;
    let mut level = D3D_FEATURE_LEVEL::default();
    unsafe {
        D3D11CreateDevice(
            adapter,
            D3D_DRIVER_TYPE_UNKNOWN,
            HMODULE::default(),
            flags,
            Some(&levels),
            D3D11_SDK_VERSION,
            Some(&mut device),
            Some(&mut level),
            Some(&mut context),
        )
    }?;
    device
        .zip(context)
        .map(|(device, context)| (device, context, level))
        .ok_or_else(windows::core::Error::empty)
}

/// Ends at the first failure, after passing it on
fn enumerate<T>(get: impl Fn(u32) -> Result<T>) -> impl Iterator<Item = Result<T>> {
    let mut index = 0;
    let mut is_done = false;
    std::iter::from_fn(move || {
        if is_done {
            return None;
        }
        let item = get(index);
        index += 1;
        is_done = item.is_err();
        match item {
            Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => None,
            item => Some(item),
        }
    })
}

pub fn enumerate_adapters(factory: &IDXGIFactory1) -> impl Iterator<Item = Result<IDXGIAdapter1>> {
    enumerate(|index| unsafe { factory.EnumAdapters1(index) })
}

pub fn enumerate_outputs(adapter: &IDXGIAdapter1) -> impl Iterator<Item = Result<IDXGIOutput>> {
    enumerate(|index| unsafe { adapter.EnumOutputs(index) })
}

pub fn create_factory() -> Option<IDXGIFactory1> {
    unsafe { CreateDXGIFactory1() }
        .inspect_err(|e| error!("Failed to create DXGIFactory1: {e}"))
        .ok()
}

/// During an enumeration the caller enters the input desktop, once for all outputs
fn can_duplicate(adapter: &IDXGIAdapter1, output: &IDXGIOutput, is_enumeration: bool) -> bool {
    let device = match create_device(adapter, D3D11_CREATE_DEVICE_FLAG::default()) {
        Ok((device, ..)) => device,
        Err(e) => {
            error!("Failed to create D3D11 device for DD test: {e}");
            return false;
        }
    };
    let output: IDXGIOutput1 = match output.cast() {
        Ok(output) => output,
        Err(e) => {
            error!("Failed to query IDXGIOutput1 from the output: {e}");
            return false;
        }
    };
    let mut error = windows::core::Error::empty();
    for _ in 0..2 {
        if !is_enumeration {
            sync_thread_desktop();
        }
        match unsafe { output.DuplicateOutput(&device) } {
            Ok(_) => return true,
            Err(e) => error = e,
        }
        // Retrying doesn't help without the permission for the current desktop
        if is_enumeration && error.code() == E_ACCESSDENIED {
            break;
        }
        sleep(Duration::from_millis(200));
    }
    error!("DuplicateOutput() test failed: {error}");
    false
}

pub struct CaptureOutput {
    pub name: String,
    pub adapter: AdapterId,
}

/// The outputs that can be captured, none if any adapter or output failed: a part of them would
/// make the capture switch monitors
pub fn enumerate_capture_outputs(
    logs_details: bool,
    only_first: bool,
    required_adapter: Option<AdapterId>,
) -> Vec<CaptureOutput> {
    if logs_details {
        debug!("Detecting monitors...");
    }
    sync_thread_desktop();
    let Some(factory) = create_factory() else {
        return Vec::new();
    };
    let enumerate_all = || -> Result<Vec<CaptureOutput>> {
        let mut outputs = Vec::new();
        for adapter in enumerate_adapters(&factory) {
            let adapter = adapter?;
            let description = unsafe { adapter.GetDesc1() }?;
            let id = description.AdapterLuid.into();
            if required_adapter.is_some_and(|required| required != id) {
                continue;
            }
            if logs_details {
                debug!(
                    "\n====== ADAPTER =====\n\
                     Device Name      : {}\n\
                     Device Vendor ID : 0x{:08X}\n\
                     Device Device ID : 0x{:08X}\n\
                     Device Video Mem : {} MiB\n\
                     Device Sys Mem   : {} MiB\n\
                     Share Sys Mem    : {} MiB\n\
                     \n    ====== OUTPUT ======\n",
                    to_string(&description.Description),
                    description.VendorId,
                    description.DeviceId,
                    description.DedicatedVideoMemory / 1_048_576,
                    description.DedicatedSystemMemory / 1_048_576,
                    description.SharedSystemMemory / 1_048_576
                );
            }
            for output in enumerate_outputs(&adapter) {
                let output = output?;
                let description = unsafe { output.GetDesc() }?;
                let name = to_string(&description.DeviceName);
                let is_attached = description.AttachedToDesktop.as_bool();
                if logs_details {
                    let rect = description.DesktopCoordinates;
                    debug!(
                        "    Output Name       : {name}\n    \
                         AttachedToDesktop : {}\n    \
                         Resolution        : {}x{}\n",
                        if is_attached { "yes" } else { "no" },
                        rect.right - rect.left,
                        rect.bottom - rect.top
                    );
                }
                if is_attached && can_duplicate(&adapter, &output, true) {
                    outputs.push(CaptureOutput { name, adapter: id });
                    if only_first {
                        return Ok(outputs);
                    }
                }
            }
        }
        Ok(outputs)
    };
    enumerate_all().unwrap_or_else(|e| {
        error!("Failed to enumerate DXGI outputs: {e}");
        Vec::new()
    })
}

/// None for no or more than one output of the name, and if its color space can't be told
pub fn is_output_hdr(name: &str) -> Option<bool> {
    if name.is_empty() {
        return None;
    }
    sync_thread_desktop();
    let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1() }.ok()?;
    let mut is_hdr = None;
    for adapter in enumerate_adapters(&factory) {
        for output in enumerate_outputs(&adapter.ok()?) {
            let output = output.ok()?;
            let description = unsafe { output.GetDesc() }.ok()?;
            if !description.AttachedToDesktop.as_bool()
                || !to_string(&description.DeviceName).eq_ignore_ascii_case(name)
            {
                continue;
            }
            if is_hdr.is_some() {
                return None;
            }
            let color = unsafe { output.cast::<IDXGIOutput6>().ok()?.GetDesc1() }.ok()?;
            is_hdr = Some(color.ColorSpace == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020);
        }
    }
    is_hdr
}

/// The adapter of the last WGC capture, with the output it was for
static LAST_WGC_ADAPTER: Mutex<Option<(AdapterId, String)>> = Mutex::new(None);

pub fn note_wgc_adapter(adapter: AdapterId, output: &str) {
    *LAST_WGC_ADAPTER.lock() = Some((adapter, output.to_owned()));
}

pub fn get_last_wgc_adapter() -> Option<(AdapterId, String)> {
    LAST_WGC_ADAPTER.lock().clone()
}

/// Empty if it's not known
pub fn get_capture_adapter_name() -> String {
    let find = || {
        let (last, _) = get_last_wgc_adapter()?;
        let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1() }.ok()?;
        enumerate_adapters(&factory)
            .flatten()
            .filter_map(|adapter| unsafe { adapter.GetDesc1() }.ok())
            .find(|description| AdapterId::from(description.AdapterLuid) == last)
            .map(|description| to_string(&description.Description))
    };
    find().unwrap_or_default()
}

/// Whether adapters came or went since the last call, true for the first one
pub fn have_adapters_changed() -> bool {
    static FACTORY: Mutex<Option<IDXGIFactory1>> = Mutex::new(None);
    let mut factory = FACTORY.lock();
    if factory
        .as_ref()
        .is_some_and(|factory| unsafe { factory.IsCurrent() }.as_bool())
    {
        return false;
    }
    *factory = None;
    *factory = create_factory();
    info!("Encoder reenumeration is required");
    true
}

pub struct Selected {
    pub adapter: IDXGIAdapter1,
    pub adapter_description: DXGI_ADAPTER_DESC1,
    pub output: IDXGIOutput,
    pub output_description: DXGI_OUTPUT_DESC,
}

/// The attached output of that name, the first one for an empty name. An adapter is given for
/// encoder probes, or as the one WGC captured on before the switch to duplication.
pub fn select(
    name: &str,
    required_adapter: Option<AdapterId>,
    wgc_adapter: Option<AdapterId>,
    is_duplicated: bool,
) -> Option<Selected> {
    let factory = create_factory()?;
    let video = settings::get().video;
    let adapter_name = video.adapter_name.to_str();
    let pnp_id = video.adapter_pnp_id.to_str();

    // The description isn't checked with a LUID: it can change, and two GPUs can have the same
    let mut configured_description = String::new();
    let selected_luid = if pnp_id.is_empty() {
        required_adapter.or(wgc_adapter)
    } else {
        match host().resolve_adapter(video.adapter_name, video.adapter_pnp_id) {
            Ok((adapter, description)) => {
                if required_adapter.is_some_and(|required| required != adapter) {
                    error!(
                        "Required encoder-probe adapter does not match configured persistent PnP identity '{pnp_id}'. Capture will not switch adapters."
                    );
                    return None;
                }
                if wgc_adapter.is_some_and(|wgc| wgc != adapter) {
                    warn!(
                        "Ignoring stale WGC adapter handoff because configured persistent PnP identity '{pnp_id}' resolved to a different current LUID."
                    );
                }
                info!(
                    "Resolved configured capture adapter '{description}' by persistent PnP identity '{pnp_id}'."
                );
                configured_description = description;
                Some(adapter)
            }
            Err(status) => {
                error!(
                    "Configured adapter_pnp_id '{pnp_id}' could not be resolved uniquely (status={status}). Capture will not fall back to a same-name or higher-memory GPU."
                );
                return None;
            }
        }
    };
    let selected_name =
        Some(&adapter_name).filter(|name| selected_luid.is_none() && !name.is_empty());

    let mut is_adapter_present = false;
    let mut has_output = false;
    for attempt in 0..2 {
        for adapter in enumerate_adapters(&factory) {
            let adapter = match adapter {
                Ok(adapter) => adapter,
                Err(e) => {
                    error!("Failed to enumerate DXGI adapters: {e}");
                    break;
                }
            };
            let Ok(adapter_description) = (unsafe { adapter.GetDesc1() }) else {
                continue;
            };
            if selected_luid.is_some_and(|luid| luid != adapter_description.AdapterLuid.into())
                || selected_name
                    .is_some_and(|name| *name != to_string(&adapter_description.Description))
            {
                continue;
            }
            is_adapter_present = true;
            for output in enumerate_outputs(&adapter) {
                let output = match output {
                    Ok(output) => output,
                    Err(e) => {
                        error!("Failed to enumerate DXGI outputs: {e}");
                        break;
                    }
                };
                let Ok(output_description) = (unsafe { output.GetDesc() }) else {
                    continue;
                };
                if !output_description.AttachedToDesktop.as_bool() {
                    continue;
                }
                has_output = true;
                if (name.is_empty() || to_string(&output_description.DeviceName) == name)
                    && (!is_duplicated || can_duplicate(&adapter, &output, false))
                {
                    return Some(Selected {
                        adapter: adapter.clone(),
                        adapter_description,
                        output,
                        output_description,
                    });
                }
            }
        }
        if attempt == 0 {
            // The display may only be asleep
            unsafe { SetThreadExecutionState(ES_DISPLAY_REQUIRED) };
            sleep(Duration::from_millis(500));
        }
    }

    if !pnp_id.is_empty() {
        let reason = if !is_adapter_present {
            "disappeared before capture initialization"
        } else if has_output {
            "does not expose the requested capture output"
        } else {
            "has no display attached to the desktop"
        };
        error!(
            "Configured adapter_pnp_id '{pnp_id}' resolved to '{configured_description}' but that exact adapter {reason}. Capture will not switch adapters."
        );
    } else if required_adapter.is_some() {
        error!(
            "Required encoder-probe adapter did not provide capture output '{name}'; probe will not switch adapters."
        );
    } else if wgc_adapter.is_some() {
        error!(
            "WGC-selected DXGI adapter did not provide capture output '{name}'; capture will not switch adapters."
        );
    } else if !adapter_name.is_empty() && !is_adapter_present {
        error!(
            "Configured adapter_name '{adapter_name}' does not match any GPU. Correct or clear Adapter Name."
        );
    } else if !adapter_name.is_empty() && !has_output {
        error!(
            "Configured adapter_name '{adapter_name}' has no display attached to the desktop. Capture will not switch GPUs."
        );
    }
    error!("Failed to locate an output device");
    None
}
