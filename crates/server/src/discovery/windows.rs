use std::ffi::c_void;
use std::sync::mpsc::{Sender, channel};

use log::{error, info};
use windows::Win32::Foundation::{DNS_REQUEST_PENDING, WIN32_ERROR};
use windows::Win32::NetworkManagement::Dns::{
    DNS_QUERY_REQUEST_VERSION1, DNS_SERVICE_CANCEL, DNS_SERVICE_INSTANCE,
    DNS_SERVICE_REGISTER_REQUEST, DnsServiceDeRegister, DnsServiceFreeInstance, DnsServiceRegister,
};
use windows::core::{Error, HSTRING, PWSTR, Result};

use crate::SERVICE_TYPE;

pub struct Publication(*const DNS_SERVICE_INSTANCE);

unsafe impl Send for Publication {}

pub fn publish(name: &str, host_name: &str, port: u16) -> Option<Publication> {
    let name = HSTRING::from(format!("{name}.{SERVICE_TYPE}.local"));
    let host_name = HSTRING::from(format!("{host_name}.local"));
    // Without properties Windows sends a TXT record with zero strings, which
    // is illegal (RFC 1035) and makes Apple's resolver reject the answer. One
    // empty property makes it send a single empty string.
    let mut keys = [PWSTR::null()];
    let mut values = [PWSTR::null()];
    let mut instance = DNS_SERVICE_INSTANCE {
        pszInstanceName: PWSTR(name.as_ptr().cast_mut()),
        pszHostName: PWSTR(host_name.as_ptr().cast_mut()),
        wPort: port,
        dwPropertyCount: 1,
        keys: keys.as_mut_ptr(),
        values: values.as_mut_ptr(),
        ..Default::default()
    };
    match request(DnsServiceRegister, &mut instance) {
        Ok(registered) => {
            info!("Registered the mDNS service");
            Some(Publication(registered))
        }
        Err(e) => {
            error!("Unable to register the mDNS service: {e}");
            None
        }
    }
}

impl Drop for Publication {
    fn drop(&mut self) {
        match request(DnsServiceDeRegister, self.0.cast_mut()) {
            Ok(instance) => {
                unsafe { DnsServiceFreeInstance(instance) };
                info!("Unregistered the mDNS service");
            }
            Err(e) => error!("Unable to unregister the mDNS service: {e}"),
        }
    }
}

struct Completion {
    status: u32,
    instance: *const DNS_SERVICE_INSTANCE,
}

unsafe impl Send for Completion {}

unsafe extern "system" fn complete(
    status: u32,
    sender: *const c_void,
    instance: *const DNS_SERVICE_INSTANCE,
) {
    let sender = unsafe { Box::from_raw(sender.cast_mut().cast::<Sender<Completion>>()) };
    let _ = sender.send(Completion { status, instance });
}

fn request(
    send: unsafe fn(*const DNS_SERVICE_REGISTER_REQUEST, Option<*mut DNS_SERVICE_CANCEL>) -> u32,
    instance: *mut DNS_SERVICE_INSTANCE,
) -> Result<*const DNS_SERVICE_INSTANCE> {
    let (sender, receiver) = channel();
    let sender = Box::into_raw(Box::new(sender));
    let request = DNS_SERVICE_REGISTER_REQUEST {
        Version: DNS_QUERY_REQUEST_VERSION1.0,
        pServiceInstance: instance,
        pRegisterCompletionCallback: Some(complete),
        pQueryContext: sender.cast(),
        ..Default::default()
    };
    let status = unsafe { send(&request, None) };
    if status != DNS_REQUEST_PENDING as u32 {
        drop(unsafe { Box::from_raw(sender) });
        return Err(Error::from(WIN32_ERROR(status)));
    }
    let Completion { status, instance } = receiver.recv().unwrap();
    if instance.is_null() {
        Err(Error::from(WIN32_ERROR(status)))
    } else {
        Ok(instance)
    }
}
