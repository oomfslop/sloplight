use std::io;

pub use rustix::thread::CapabilitySet;
use rustix::thread::{self, CapabilitySets};

fn set_verified(sets: CapabilitySets) -> io::Result<()> {
    thread::set_capabilities(None, sets)?;
    if thread::capabilities(None)? != sets {
        return Err(io::Error::from_raw_os_error(libc::EPERM));
    }
    Ok(())
}

/// Fails unless the program was started with exactly these permitted capabilities and no others,
/// effective and inheritable ones included
pub fn require_only_permitted(permitted: CapabilitySet) -> io::Result<()> {
    let expected = CapabilitySets {
        effective: CapabilitySet::empty(),
        permitted,
        inheritable: CapabilitySet::empty(),
    };
    if thread::capabilities(None)? != expected {
        return Err(io::Error::from_raw_os_error(libc::EPERM));
    }
    clear_ambient()?;
    set_verified(expected)
}

pub fn set_effective(effective: CapabilitySet) -> io::Result<()> {
    set_verified(CapabilitySets {
        effective,
        ..thread::capabilities(None)?
    })
}

pub fn drop_all() -> io::Result<()> {
    set_verified(CapabilitySets {
        effective: CapabilitySet::empty(),
        permitted: CapabilitySet::empty(),
        inheritable: CapabilitySet::empty(),
    })
}

pub fn clear_ambient() -> io::Result<()> {
    Ok(thread::clear_ambient_capability_set()?)
}

pub fn require_empty_ambient() -> io::Result<()> {
    for capability in 0..4096 {
        let is_set = unsafe {
            libc::prctl(
                libc::PR_CAP_AMBIENT,
                libc::PR_CAP_AMBIENT_IS_SET as libc::c_ulong,
                capability as libc::c_ulong,
                0 as libc::c_ulong,
                0 as libc::c_ulong,
            )
        };
        if is_set > 0 {
            return Err(io::Error::from_raw_os_error(libc::EPERM));
        }
        if is_set < 0 {
            let error = io::Error::last_os_error();
            // The kernel knows no more capabilities
            if error.raw_os_error() == Some(libc::EINVAL) {
                return Ok(());
            }
            return Err(error);
        }
    }
    Err(io::Error::from_raw_os_error(libc::EOVERFLOW))
}

pub fn set_no_new_privileges() -> io::Result<()> {
    thread::set_no_new_privs(true)?;
    if !thread::no_new_privs()? {
        return Err(io::Error::from_raw_os_error(libc::EPERM));
    }
    Ok(())
}
