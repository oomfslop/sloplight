use std::ffi::{CString, c_char, c_void};
use std::ptr::{null, null_mut};

use log::{error, info};

use crate::SERVICE_TYPE;

unsafe extern "C" {
    fn DNSServiceRegister(
        service: *mut *mut c_void,
        flags: u32,
        interface: u32,
        name: *const c_char,
        service_type: *const c_char,
        domain: *const c_char,
        host: *const c_char,
        port: u16,
        txt_length: u16,
        txt: *const c_void,
        callback: *const c_void,
        context: *mut c_void,
    ) -> i32;
    fn DNSServiceRefDeallocate(service: *mut c_void);
}

pub struct Publication(*mut c_void);

unsafe impl Send for Publication {}

/// Bonjour names the service and its host itself.
pub fn publish(_name: &str, _host_name: &str, port: u16) -> Option<Publication> {
    let service_type = CString::new(SERVICE_TYPE).unwrap();
    let mut service = null_mut();
    let status = unsafe {
        DNSServiceRegister(
            &mut service,
            0,
            0,
            null(),
            service_type.as_ptr(),
            null(),
            null(),
            port.to_be(),
            0,
            null(),
            null(),
            null_mut(),
        )
    };
    if status != 0 {
        error!("Failed to register the DNS service: error {status}");
        return None;
    }
    info!("Registered the DNS service");
    Some(Publication(service))
}

impl Drop for Publication {
    fn drop(&mut self) {
        unsafe { DNSServiceRefDeallocate(self.0) };
        info!("Unregistered the DNS service");
    }
}
