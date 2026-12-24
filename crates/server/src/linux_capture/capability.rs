//! The capabilities of the process, which are effective for as short as possible

use std::fmt;
use std::io;
use std::marker::PhantomData;
use std::process;

use log::error;

const VERSION_3: u32 = 0x2008_0522;

#[repr(u32)]
#[derive(Clone, Copy)]
pub enum Capability {
    SysAdmin = 1 << 21,
    SysNice = 1 << 23,
}

/// Those the server can have
pub const ALL: [Capability; 2] = [Capability::SysAdmin, Capability::SysNice];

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

/// Whether any of them can be used
pub fn is_permitted(capabilities: &[Capability]) -> bool {
    let sets = read()
        .inspect_err(|e| error!("Failed to get process capabilities: {e}"))
        .unwrap_or_default();
    capabilities
        .iter()
        .any(|capability| (sets[0].effective | sets[0].permitted) & *capability as u32 != 0)
}

/// Drops them for good, or only makes them ineffective
pub fn relinquish(capabilities: &[Capability], keeps_permitted: bool) -> io::Result<()> {
    let mut sets = read()?;
    for capability in capabilities {
        sets[0].effective &= !(*capability as u32);
        if !keeps_permitted {
            sets[0].permitted &= !(*capability as u32);
        }
    }
    write(&sets)?;
    if read()? != sets {
        return Err(io::Error::other(
            "other capabilities are set than were asked for",
        ));
    }
    // It's off for executables with capabilities. KWin looks at /proc/<pid>/exe to allow its
    // privileged protocols.
    if unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 1) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn abort(operation: &str) -> ! {
    eprintln!("Vibeshine capability safety failure while {operation}; aborting.");
    process::abort()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RaiseError {
    /// The process may not have the capability
    Unavailable,
    Failed,
}

impl fmt::Display for RaiseError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(match self {
            Self::Unavailable => "the capability is not permitted",
            Self::Failed => "the capability could not be raised safely",
        })
    }
}

/// Makes no capability effective when it goes out of scope, on the thread that made it
pub struct Raised(PhantomData<*const ()>);

impl Raised {
    pub fn raise(capability: Capability) -> Result<Self, RaiseError> {
        let mut sets = read().map_err(|_| RaiseError::Failed)?;
        if sets[0].permitted & capability as u32 == 0 {
            return Err(RaiseError::Unavailable);
        }
        sets[0].effective = capability as u32;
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

impl Drop for Raised {
    fn drop(&mut self) {
        if !clear_effective() {
            abort("clearing and verifying effective capabilities at scope exit");
        }
    }
}
