//! Raises CAP_SYS_ADMIN on this thread for as short as possible

use std::fmt;
use std::io;
use std::marker::PhantomData;
use std::process;

const VERSION_3: u32 = 0x2008_0522;
const CAP_SYS_ADMIN: u32 = 1 << 21;

#[repr(C)]
struct Header {
    version: u32,
    pid: i32,
}

/// The low and the high 32 capabilities
type Sets = [Set; 2];

#[repr(C)]
#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Set {
    effective: u32,
    permitted: u32,
    inheritable: u32,
}

fn read() -> io::Result<Sets> {
    let mut header = Header {
        version: VERSION_3,
        pid: 0,
    };
    let mut sets = Sets::default();
    if unsafe { libc::syscall(libc::SYS_capget, &mut header, sets.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(sets)
}

fn write(sets: &Sets) -> io::Result<()> {
    let mut header = Header {
        version: VERSION_3,
        pid: 0,
    };
    if unsafe { libc::syscall(libc::SYS_capset, &mut header, sets.as_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Whether no capability is effective, and nothing else changed
fn clear_effective() -> bool {
    let Ok(mut sets) = read() else {
        return false;
    };
    for set in &mut sets {
        set.effective = 0;
    }
    write(&sets).is_ok() && read().is_ok_and(|verified| verified == sets)
}

fn abort(operation: &str) -> ! {
    eprintln!("Vibeshine capability safety failure while {operation}; aborting.");
    process::abort()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RaiseError {
    /// The process may not have the capability
    Unavailable,
    Failed,
}

impl fmt::Display for RaiseError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(match self {
            Self::Unavailable => "CAP_SYS_ADMIN is not permitted",
            Self::Failed => "CAP_SYS_ADMIN could not be raised safely",
        })
    }
}

/// Makes no capability effective when it goes out of scope, on the thread that made it
pub(super) struct Admin(PhantomData<*const ()>);

impl Admin {
    pub(super) fn raise() -> Result<Self, RaiseError> {
        let mut sets = read().map_err(|_| RaiseError::Failed)?;
        if sets[0].permitted & CAP_SYS_ADMIN == 0 {
            return Err(RaiseError::Unavailable);
        }
        sets[0].effective = CAP_SYS_ADMIN;
        sets[1].effective = 0;
        if write(&sets).is_err() {
            if !clear_effective() {
                abort("clearing effective capabilities after a failed raise");
            }
            return Err(RaiseError::Failed);
        }
        if read().ok() != Some(sets) {
            clear_effective();
            abort("verifying the exact raised capability set");
        }
        Ok(Self(PhantomData))
    }
}

impl Drop for Admin {
    fn drop(&mut self) {
        if !clear_effective() {
            abort("clearing and verifying effective capabilities at scope exit");
        }
    }
}
