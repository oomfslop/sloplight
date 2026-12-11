use std::ptr::null_mut;

use sdl3_sys::everything::*;
use windows::Wdk::Graphics::Direct3D::*;
use windows::Win32::Foundation::{HWND, LUID, STATUS_GRAPHICS_PRESENT_OCCLUDED};
use windows::Win32::Graphics::Gdi::*;
use windows::core::PCWSTR;

// Useful references:
// https://bugs.chromium.org/p/chromium/issues/detail?id=467617
// https://chromium.googlesource.com/chromium/src.git/+/c564f2fe339b2b2abb0c8773c90c83215670ea71/gpu/ipc/service/gpu_vsync_provider_win.cc

/// Waits for the vertical blank of the monitor the window is on
pub struct VsyncSource {
    window: HWND,
    monitor: HMONITOR,
    adapter: D3DKMT_WAITFORVERTICALBLANKEVENT,
    adapter_luid: LUID,
}

// SAFETY: window and monitor handles can be used from any thread
unsafe impl Send for VsyncSource {}

impl VsyncSource {
    pub fn new(window: *mut SDL_Window) -> VsyncSource {
        let hwnd = unsafe { SDL_GetPointerProperty(SDL_GetWindowProperties(window), SDL_PROP_WINDOW_WIN32_HWND_POINTER, null_mut()) };
        VsyncSource { window: HWND(hwnd), monitor: Default::default(), adapter: Default::default(), adapter_luid: Default::default() }
    }

    pub fn wait_for_vsync(&mut self) -> bool {
        // If the monitor has changed from last time, open the new adapter
        let monitor = unsafe { MonitorFromWindow(self.window, MONITOR_DEFAULTTONEAREST) };
        if monitor.is_invalid() || monitor != self.monitor {
            self.close_adapter();
            if monitor.is_invalid() || !self.open_adapter(monitor) {
                return false;
            }
        }
        let status = unsafe { D3DKMTWaitForVerticalBlankEvent(&self.adapter) };
        if status.is_err() {
            if status != STATUS_GRAPHICS_PRESENT_OCCLUDED {
                error!("D3DKMTWaitForVerticalBlankEvent() failed: {:x}", status.0);
            }
            self.close_adapter();
            return false;
        }
        true
    }

    fn open_adapter(&mut self, monitor: HMONITOR) -> bool {
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
        if !unsafe { GetMonitorInfoW(monitor, &mut info.monitorInfo) }.as_bool() {
            error!("GetMonitorInfo() failed");
            return false;
        }
        let device = PCWSTR(info.szDevice.as_ptr());
        let mut params = D3DKMT_OPENADAPTERFROMHDC { hDc: unsafe { CreateDCW(None, device, None, None) }, ..Default::default() };
        if params.hDc.is_invalid() {
            error!("CreateDC() failed");
            return false;
        }
        let status = unsafe { D3DKMTOpenAdapterFromHdc(&mut params) };
        let _ = unsafe { DeleteDC(params.hDc) };
        if status.is_err() {
            error!("D3DKMTOpenAdapterFromHdc() failed: {:x}", status.0);
            return false;
        }
        // VidPnSourceId is scoped to the adapter, so we must also check the adapter LUID
        if self.adapter_luid != params.AdapterLuid || self.adapter.VidPnSourceId != params.VidPnSourceId {
            info!("Monitor changed: {}", String::from_utf16_lossy(&info.szDevice).trim_end_matches('\0'));
        }
        self.adapter = D3DKMT_WAITFORVERTICALBLANKEVENT { hAdapter: params.hAdapter, hDevice: 0, VidPnSourceId: params.VidPnSourceId };
        self.adapter_luid = params.AdapterLuid;
        self.monitor = monitor;
        true
    }

    fn close_adapter(&mut self) {
        if self.adapter.hAdapter != 0 {
            let _ = unsafe { D3DKMTCloseAdapter(&D3DKMT_CLOSEADAPTER { hAdapter: self.adapter.hAdapter }) };
            self.adapter.hAdapter = 0;
        }
        self.monitor = Default::default();
    }
}

impl Drop for VsyncSource {
    fn drop(&mut self) {
        self.close_adapter();
    }
}
