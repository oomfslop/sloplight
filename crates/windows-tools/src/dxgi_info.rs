//! Prints the connected displays and GPUs
use windows::Win32::{
    Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1},
    UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext},
};

pub fn run() -> windows::core::Result<i32> {
    let read_string = |s: &[u16]| String::from_utf16_lossy(s.split(|&c| c == 0).next().unwrap());
    unsafe {
        // Sizes are scaled by the DPI otherwise
        _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
        for adapter in (0..).map_while(|i| factory.EnumAdapters1(i).ok()) {
            let desc = adapter.GetDesc1()?;
            println!("====== ADAPTER =====");
            println!("Device Name       : {}", read_string(&desc.Description));
            println!("Device Vendor ID  : 0x{:08X}", desc.VendorId);
            println!("Device Device ID  : 0x{:08X}", desc.DeviceId);
            println!(
                "Device Video Mem  : {} MiB",
                desc.DedicatedVideoMemory / 1048576
            );
            println!(
                "Device Sys Mem    : {} MiB",
                desc.DedicatedSystemMemory / 1048576
            );
            println!(
                "Share Sys Mem     : {} MiB",
                desc.SharedSystemMemory / 1048576
            );
            for (i, output) in (0..).map_while(|i| adapter.EnumOutputs(i).ok()).enumerate() {
                if i == 0 {
                    println!("\n    ====== OUTPUT ======");
                }
                let desc = output.GetDesc()?;
                let area = desc.DesktopCoordinates;
                println!("    Output Name       : {}", read_string(&desc.DeviceName));
                println!(
                    "    AttachedToDesktop : {}",
                    if desc.AttachedToDesktop.as_bool() {
                        "yes"
                    } else {
                        "no"
                    }
                );
                println!(
                    "    Resolution        : {}x{}",
                    area.right - area.left,
                    area.bottom - area.top
                );
            }
            println!();
        }
    }
    Ok(0)
}
