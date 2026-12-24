// Copyright (c) 2026 Chase Payne
// SPDX-License-Identifier: MIT

//! A connection to the Vibeshine virtual gamepad driver, which removes the devices created over
//! it when it closes. Failures are Win32 error codes.

use std::os::windows::io::OwnedHandle;
use std::thread;
use std::time::Duration;

use windows::Win32::Foundation::{
    ERROR_BUSY, ERROR_INVALID_DATA, ERROR_INVALID_FUNCTION, ERROR_INVALID_USER_BUFFER,
    ERROR_NOT_FOUND, ERROR_NOT_READY, ERROR_NOT_SUPPORTED, ERROR_REVISION_MISMATCH, GENERIC_READ,
    GENERIC_WRITE,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_NONE, OPEN_EXISTING, SECURITY_CONTEXT_TRACKING,
    SECURITY_IMPERSONATION, SECURITY_SQOS_PRESENT,
};
use windows::Win32::System::IO::DeviceIoControl;
use windows::core::GUID;

use super::device::{
    FILE_DEVICE_UNKNOWN, READ_ACCESS, WRITE_ACCESS, get_error_code, list_interfaces,
    make_control_code,
};
use super::vhf_protocol::{
    KEYBOARD_MOUSE_VERSION, Profile, VERSION, encode_request, has_valid_header,
};
use crate::win::{borrow, own};

const QUERY: u32 = 0x800;
pub const CREATE: u32 = 0x801;
pub const DESTROY: u32 = 0x802;
pub const INPUT: u32 = 0x803;
const FEEDBACK: u32 = 0x804;
pub const TOUCH: u32 = 0x805;
pub const MOTION: u32 = 0x806;
pub const BATTERY: u32 = 0x807;
const STEAM_ATTRIBUTES: u32 = 0x808;
const QUERY_KEYBOARD_MOUSE: u32 = 0x820;
pub const OPEN_KEYBOARD_MOUSE: u32 = 0x821;
pub const CLOSE_KEYBOARD_MOUSE: u32 = 0x822;
pub const KEY: u32 = 0x823;
pub const BUTTON: u32 = 0x824;
pub const RELATIVE: u32 = 0x825;
pub const ABSOLUTE: u32 = 0x826;
pub const ABORT_KEYBOARD_MOUSE: u32 = 0x827;
pub const CONSUMER: u32 = 0x828;

/// Bound to one coordinate domain
pub const CAPABILITY_BOUND_ABSOLUTE: u32 = 0x08;
/// The domain is the primary display, not the virtual desktop
pub const CAPABILITY_PRIMARY_ABSOLUTE: u32 = 0x10;
pub const CAPABILITY_CONSUMER: u32 = 0x20;

pub struct Client {
    device: OwnedHandle,
    profiles: u32,
    pub maximum_controllers: u32,
}

pub struct KeyboardMouse {
    pub capabilities: u32,
    pub absolute_generation: u32,
}

impl Client {
    pub fn connect() -> Result<Client, u32> {
        let mut error = ERROR_NOT_FOUND.0;
        for path in list_interfaces(&GUID::from_u128(0x27debbf5_1d1e_4e9c_906d_d104b1418b2b)) {
            let device = unsafe {
                CreateFileW(
                    &path,
                    (GENERIC_READ | GENERIC_WRITE).0,
                    FILE_SHARE_NONE,
                    None,
                    OPEN_EXISTING,
                    FILE_ATTRIBUTE_NORMAL
                        | SECURITY_SQOS_PRESENT
                        | SECURITY_IMPERSONATION
                        | SECURITY_CONTEXT_TRACKING,
                    None,
                )
            };
            let opened = device
                .map_err(|e| get_error_code(&e))
                .and_then(|device| Client::open(own(device)));
            match opened {
                Ok(client) => return Ok(client),
                Err(e) => error = e,
            }
        }
        Err(error)
    }

    fn open(device: OwnedHandle) -> Result<Client, u32> {
        let mut client = Client {
            device,
            profiles: 0,
            maximum_controllers: 0,
        };
        let mut info = [0; 28];
        let size = client.issue(QUERY, &encode_request(VERSION, &[]), &mut info)?;
        let word =
            |at: usize| u32::from_le_bytes([info[at], info[at + 1], info[at + 2], info[at + 3]]);
        let versions = word(8) as u16..=(word(8) >> 16) as u16;
        // The device query carries no counters at 24: a set byte there is another protocol
        // generation
        if size != info.len()
            || !has_valid_header(&info, VERSION)
            || !versions.contains(&VERSION)
            || !(1..=16).contains(&word(20))
            || word(24) != 0
        {
            return Err(ERROR_REVISION_MISMATCH.0);
        }
        client.profiles = word(12);
        client.maximum_controllers = word(20);
        Ok(client)
    }

    pub fn offers(&self, profile: Profile) -> bool {
        self.profiles & profile.bit() != 0
    }

    pub fn has_profiles(&self) -> bool {
        self.profiles != 0
    }

    pub fn send(&self, function: u32, request: &[u8]) -> Result<(), u32> {
        self.issue(function, request, &mut []).map(|_| ())
    }

    pub fn create_controller(&self, id: u32, profile: Profile) -> Result<(), u32> {
        if !self.offers(profile) {
            return Err(ERROR_NOT_SUPPORTED.0);
        }
        let fields: [&[u8]; 3] = [&id.to_le_bytes(), &(profile as u16).to_le_bytes(), &[0; 2]];
        self.send(CREATE, &encode_request(VERSION, &fields))
    }

    pub fn destroy_controller(&self, id: u32) -> Result<(), u32> {
        self.send(DESTROY, &encode_request(VERSION, &[&id.to_le_bytes()]))
    }

    pub fn poll_feedback(&self, id: u32) -> Result<[u8; 48], u32> {
        let mut event = [0; 48];
        let request = encode_request(VERSION, &[&id.to_le_bytes()]);
        if self.issue(FEEDBACK, &request, &mut event)? != event.len() {
            return Err(ERROR_INVALID_DATA.0);
        }
        Ok(event)
    }

    /// What the driver discarded for the controller: haptics, settings, input transitions and
    /// unknown commands, 255 for that or more
    pub fn query_counters(&self, id: u32) -> Result<[u8; 4], u32> {
        let mut info = [0; 28];
        let request = encode_request(VERSION, &[&id.to_le_bytes()]);
        let size = self.issue(QUERY, &request, &mut info)?;
        if size != info.len() || !has_valid_header(&info, VERSION) {
            return Err(ERROR_INVALID_DATA.0);
        }
        Ok([info[24], info[25], info[26], info[27]])
    }

    /// ERROR_REVISION_MISMATCH from a driver built before this request
    pub fn set_attributes(&self, request: &[u8]) -> Result<(), u32> {
        self.send(STEAM_ATTRIBUTES, request).map_err(|e| {
            if e == ERROR_INVALID_FUNCTION.0 {
                ERROR_REVISION_MISMATCH.0
            } else {
                e
            }
        })
    }

    pub fn query_keyboard_mouse(&self) -> Result<KeyboardMouse, u32> {
        const RELATIVE_CAPABILITIES: u32 = 0x07;
        let mut info = [0; 24];
        let request = encode_request(KEYBOARD_MOUSE_VERSION, &[]);
        let size = self.issue(QUERY_KEYBOARD_MOUSE, &request, &mut info)?;
        let word =
            |at: usize| u32::from_le_bytes([info[at], info[at + 1], info[at + 2], info[at + 3]]);
        let (capabilities, queue_capacity, absolute_generation) = (word(8), word(12), word(16));
        let bound = capabilities & CAPABILITY_BOUND_ABSOLUTE != 0;
        if size != info.len()
            || !has_valid_header(&info, KEYBOARD_MOUSE_VERSION)
            || word(20) != 0
            || capabilities > 0x3F
            || capabilities & RELATIVE_CAPABILITIES != RELATIVE_CAPABILITIES
            || queue_capacity < 2
            || (capabilities & CAPABILITY_PRIMARY_ABSOLUTE != 0 && !bound)
            || bound != (absolute_generation != 0)
        {
            return Err(ERROR_INVALID_DATA.0);
        }
        Ok(KeyboardMouse {
            capabilities,
            absolute_generation,
        })
    }

    pub fn control_keyboard_mouse(&self, function: u32) -> Result<(), u32> {
        self.send(function, &encode_request(KEYBOARD_MOUSE_VERSION, &[]))
    }

    /// Waits up to 20 ms for the driver's queue
    pub fn submit_keyboard_mouse(&self, function: u32, event: &[u8]) -> Result<(), u32> {
        let request = encode_request(KEYBOARD_MOUSE_VERSION, &[event]);
        for attempt in 0..20 {
            if attempt != 0 {
                thread::sleep(Duration::from_millis(1));
            }
            let mut response = [0; 16];
            // Only the driver's own reply says that a busy event was not taken
            let size = self.issue(function, &request, &mut response).map_err(|e| {
                if e == ERROR_BUSY.0 {
                    ERROR_NOT_READY.0
                } else {
                    e
                }
            })?;
            if size != response.len()
                || !has_valid_header(&response, KEYBOARD_MOUSE_VERSION)
                || response[12..] != [0; 4]
            {
                return Err(ERROR_INVALID_DATA.0);
            }
            match response[8..12] {
                [0, 0, 0, 0] => return Ok(()),
                [1, 0, 0, 0] => {}
                _ => return Err(ERROR_INVALID_DATA.0),
            }
        }
        Err(ERROR_BUSY.0)
    }

    fn issue(&self, function: u32, request: &[u8], response: &mut [u8]) -> Result<usize, u32> {
        let mut size = 0;
        unsafe {
            DeviceIoControl(
                borrow(&self.device),
                make_control_code(FILE_DEVICE_UNKNOWN, function, READ_ACCESS | WRITE_ACCESS),
                Some(request.as_ptr().cast()),
                request.len() as u32,
                Some(response.as_mut_ptr().cast()),
                response.len() as u32,
                Some(&mut size),
                None,
            )
        }
        .map(|()| size as usize)
        .map_err(|e| {
            // The driver pins every request to its own protocol version and size
            let code = get_error_code(&e);
            if code == ERROR_INVALID_USER_BUFFER.0 {
                ERROR_REVISION_MISMATCH.0
            } else {
                code
            }
        })
    }
}
