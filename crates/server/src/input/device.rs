//! Access to the virtual controller drivers

use windows::Win32::Devices::DeviceAndDriverInstallation::{
    CM_GET_DEVICE_INTERFACE_LIST_PRESENT, CM_Get_Device_Interface_List_SizeW,
    CM_Get_Device_Interface_ListW, CR_BUFFER_SMALL, CR_SUCCESS,
};
use windows::Win32::Foundation::WIN32_ERROR;
use windows::core::{Error, GUID, HSTRING, PCWSTR};

/// `CTL_CODE` with METHOD_BUFFERED
pub const fn make_control_code(device_type: u32, function: u32, access: u32) -> u32 {
    device_type << 16 | access << 14 | function << 2
}

pub const FILE_DEVICE_UNKNOWN: u32 = 0x22;
pub const READ_ACCESS: u32 = 1;
pub const WRITE_ACCESS: u32 = 2;

pub fn get_error_code(error: &Error) -> u32 {
    WIN32_ERROR::from_error(error).map_or(error.code().0 as u32, |code| code.0)
}

/// The paths of the present device interfaces
pub fn list_interfaces(class: &GUID) -> Vec<HSTRING> {
    // The list can change while it is being sized
    for _ in 0..4 {
        let mut length = 0;
        let flags = CM_GET_DEVICE_INTERFACE_LIST_PRESENT;
        if unsafe { CM_Get_Device_Interface_List_SizeW(&mut length, class, PCWSTR::null(), flags) }
            != CR_SUCCESS
        {
            break;
        }
        let mut paths = vec![0; length as usize];
        match unsafe { CM_Get_Device_Interface_ListW(class, PCWSTR::null(), &mut paths, flags) } {
            CR_BUFFER_SMALL => {}
            CR_SUCCESS => {
                return paths
                    .split(|c| *c == 0)
                    .filter(|path| !path.is_empty())
                    .map(HSTRING::from_wide)
                    .collect();
            }
            _ => break,
        }
    }
    Vec::new()
}
