use std::ffi::{CStr, CString};
use std::mem::{size_of, zeroed};
use std::ptr;

use mach2::mach_init::mach_host_self;

use super::{Info, Interface, Stats};

pub type InterfaceId = String;

fn read_sysctl(name: &CStr) -> Option<Vec<u8>> {
    let mut length = 0;
    let read = |data: *mut u8, length: &mut usize| unsafe {
        libc::sysctlbyname(name.as_ptr(), data.cast(), length, ptr::null_mut(), 0) == 0
    };
    if !read(ptr::null_mut(), &mut length) || length == 0 {
        return None;
    }
    let mut value = vec![0; length];
    read(value.as_mut_ptr(), &mut length).then(|| {
        value.truncate(length);
        value
    })
}

fn read_sysctl_text(name: &CStr) -> String {
    let value = read_sysctl(name).unwrap_or_default();
    String::from_utf8_lossy(value.strip_suffix(b"\0").unwrap_or(&value)).into_owned()
}

pub fn read_cpu_times() -> Option<(u64, u64)> {
    let mut load: libc::host_cpu_load_info = unsafe { zeroed() };
    let mut count = libc::HOST_CPU_LOAD_INFO_COUNT;
    let status = unsafe {
        libc::host_statistics(
            mach_host_self(),
            libc::HOST_CPU_LOAD_INFO,
            (&raw mut load).cast(),
            &mut count,
        )
    };
    if status != libc::KERN_SUCCESS {
        return None;
    }
    let total: u64 = load.cpu_ticks.iter().map(|ticks| u64::from(*ticks)).sum();
    let idle = u64::from(load.cpu_ticks[libc::CPU_STATE_IDLE as usize]);
    Some((total - idle, total))
}

/// Used and total bytes. Used is near Activity Monitor's app, wired and compressed memory.
pub fn read_memory() -> Option<(u64, u64)> {
    let total = u64::from_ne_bytes(read_sysctl(c"hw.memsize")?.try_into().ok()?);
    let mut memory: libc::vm_statistics64 = unsafe { zeroed() };
    let mut count = libc::HOST_VM_INFO64_COUNT;
    let status = unsafe {
        libc::host_statistics64(
            mach_host_self(),
            libc::HOST_VM_INFO64,
            (&raw mut memory).cast(),
            &mut count,
        )
    };
    let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if status != libc::KERN_SUCCESS || page_size <= 0 {
        return None;
    }
    let pages = u64::from(memory.active_count)
        + u64::from(memory.wire_count)
        + u64::from(memory.compressor_page_count);
    Some((pages * page_size as u64, total))
}

/// The interface of the default IPv4 route
pub fn find_interface() -> Option<InterfaceId> {
    let mut mib = [
        libc::CTL_NET,
        libc::PF_ROUTE,
        0,
        libc::AF_INET,
        libc::NET_RT_DUMP,
        0,
    ];
    let mut length = 0;
    let mut read = |data: *mut u8, length: &mut usize| unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as u32,
            data.cast(),
            length,
            ptr::null_mut(),
            0,
        ) == 0
    };
    if !read(ptr::null_mut(), &mut length) || length == 0 {
        return None;
    }
    let mut routes = vec![0u8; length];
    if !read(routes.as_mut_ptr(), &mut length) {
        return None;
    }
    let mut routes = &routes[..length];
    let header_size = size_of::<libc::rt_msghdr>();
    while routes.len() >= header_size {
        let header: libc::rt_msghdr = unsafe { ptr::read_unaligned(routes.as_ptr().cast()) };
        let length = usize::from(header.rtm_msglen);
        if i32::from(header.rtm_version) != libc::RTM_VERSION
            || length < header_size
            || length > routes.len()
        {
            return None;
        }
        let (message, rest) = routes.split_at(length);
        routes = rest;
        let address = &message[header_size..];
        let flags = libc::RTF_UP | libc::RTF_GATEWAY;
        if header.rtm_flags & flags != flags || address.len() < size_of::<libc::sockaddr_in>() {
            continue;
        }
        let destination: libc::sockaddr_in =
            unsafe { ptr::read_unaligned(address.as_ptr().cast()) };
        if i32::from(destination.sin_family) != libc::AF_INET || destination.sin_addr.s_addr != 0 {
            continue;
        }
        let mut name = [0; libc::IF_NAMESIZE];
        if !unsafe { libc::if_indextoname(header.rtm_index.into(), name.as_mut_ptr()) }.is_null() {
            let name = unsafe { CStr::from_ptr(name.as_ptr()) };
            return Some(name.to_string_lossy().into_owned());
        }
    }
    None
}

pub fn read_interface(name: &InterfaceId) -> Option<Interface> {
    let wanted = CString::new(name.as_str()).ok()?;
    let mut list = ptr::null_mut();
    if unsafe { libc::getifaddrs(&mut list) } != 0 {
        return None;
    }
    let mut found = None;
    let mut next = list;
    while let Some(entry) = unsafe { next.as_ref() } {
        next = entry.ifa_next;
        if entry.ifa_addr.is_null()
            || i32::from(unsafe { (*entry.ifa_addr).sa_family }) != libc::AF_LINK
            || unsafe { CStr::from_ptr(entry.ifa_name) } != wanted.as_c_str()
        {
            continue;
        }
        if let Some(data) = unsafe { entry.ifa_data.cast::<libc::if_data>().as_ref() } {
            found = Some(Interface {
                name: name.clone(),
                link_speed_mbps: u64::from(data.ifi_baudrate) / 1_000_000,
                received_bytes: data.ifi_ibytes.into(),
                sent_bytes: data.ifi_obytes.into(),
            });
            break;
        }
    }
    unsafe { libc::freeifaddrs(list) };
    found
}

/// macOS has no public API for the GPU's load, temperature and memory
pub struct Sensors;

impl Sensors {
    pub fn new() -> Self {
        Sensors
    }

    pub fn sample(&mut self, _: &mut Stats) {}

    pub fn fill_info(&self, info: &mut Info) {
        info.gpu_model = read_sysctl_text(c"hw.model");
        info.cpu_model = read_sysctl_text(c"machdep.cpu.brand_string");
        if info.cpu_model.is_empty() {
            info.cpu_model = info.gpu_model.clone();
        }
        info.cpu_logical_cores = read_sysctl(c"hw.logicalcpu")
            .and_then(|cores| cores.try_into().ok())
            .map_or(0, i32::from_ne_bytes);
    }

    pub fn reset_rates(&mut self) {}
}
